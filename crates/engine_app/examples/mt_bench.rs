//! MT-1 multithreading, frame-pacing, SMT/cache, and audio-stability baseline harness.
//!
//! Exercises the unmodified engine runtime across all four MT closure scenarios:
//! - `light`: minimal scene (32 cubes, directional sun) + live WASAPI audio
//! - `sponza`: cooked Sponza pack, 2,000 movers, 64 skinned Foxes, 7 shadowed lights + audio
//! - `stress20k`: cooked Sponza pack, 20,000 movers, 64 skinned Foxes, 7 shadowed lights + audio
//! - `mixed`: Sponza + streaming + 512 awake colliding Jolt 3D bodies (exceeding Jolt's
//!   `single_thread_below = 300` threshold) + Sponza Detour `NavMesh` queries every frame
//!   + live WASAPI audio (128 voices, 9 buses, 26 DSP effects, 8 streams)
//! - `mixed-bg`: `mixed` plus an 8-worker `BelowNormal` background CPU/compression pool
//!   mirroring `engine_app::loading.rs` to expose SMT/cache contention on frame & audio
//!
//! Reports p50/p95/p99/max for CPU frame, per-stage timings, frame interval, GPU frame,
//! input-to-GPU-done latency, navigation delivery latency & 1/10/100/500/1000 query scaling,
//! WASAPI audio render/interval histograms (% of device period, `late_wakes`, `empty_wakes`,
//! `stream_underruns`), active OS thread count, main-thread & worker CPU migrations / SMT
//! sibling collisions, steady-state Rust allocations, and simulation determinism hash.
//!
//! ```text
//! cargo run -p engine_app --release --example mt_bench -- \
//!     --scenario mixed --pack target/audit/sponza.pack --frames 720 \
//!     --pipeline-cache target/mt-1/rtx-cache
//! ```

#![allow(
    missing_docs,
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]

#[cfg(not(windows))]
fn main() {
    println!("mt_bench: Windows only");
}

#[cfg(windows)]
fn main() {
    win::run();
}

#[cfg(windows)]
mod win {
    use engine_anim::{Pose, for_each_parallel, local_to_model, skinning_matrices};
    use engine_app::{FrameParts, Game, Player, PlayerSettings, Window};
    use engine_assets::colliders::cook_colliders;
    use engine_assets::navigation::level_triangles;
    use engine_assets::{CookSettings, CookedSkin, DerivedDataCache, cook_scene, import_gltf};
    use engine_audio::dsp::{Biquad, Compressor, Limiter, Reverb};
    use engine_audio::output::{Output, OutputConfig};
    use engine_audio::{
        Audio, AudioConfig, BusId, Clip, DecodeError, Decoder, Emitter, PlayParams, SendTap,
    };
    use engine_core::alloc::EngineAllocator;
    use engine_core::hash::StableHasher;
    use engine_core::jobs::ThreadPool;
    use engine_core::math::{Affine3A, Mat4, Quat, Vec3};
    use engine_ecs::{Entity, GlobalTransform, QueryState, Transform, World, pod_component};
    use engine_latency::LowLatency;
    use engine_nav::{
        BakeSettings, NavMesh, NavPathQueue, NavPathQueueConfig, PathRequest, PathStatus,
        PathTicket, PollResult, bake,
    };
    use engine_physics::{BodyDesc, BodyId, PhysicsBackend, PhysicsSettings, ShapeDesc};
    use engine_physics_jolt::JoltBackend;
    use engine_platform::cpu::{CpuSet, CpuTopology};
    use engine_platform::thread::{
        ThreadPriority, set_current_thread_priority, set_process_default_cpu_sets,
    };
    use engine_render::material::MaterialDesc;
    use engine_render::mesh::{MeshData, cube};
    use engine_render::skinning::{SkinnedId, SkinnedMeshData};
    use engine_render::texture_pool::{TextureId, TextureLevels};
    use engine_rhi::ash::vk;
    use engine_rhi::{Allocation, MemoryLocation};
    use engine_runtime::{MeshRenderer, PointLight, SkinnedMesh, SpotLight, Sun, look_rotation};
    use engine_streaming::{material_desc, texture_format};
    use std::alloc::{GlobalAlloc, Layout};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    /// Warm-up frames excluded from steady-state statistics.
    const WARMUP: usize = 120;

    /// Counting allocator wrapping `EngineAllocator` to measure steady-state Rust allocations
    /// in release builds without modifying engine crates.
    struct CountingAlloc {
        inner: EngineAllocator,
    }

    static ALLOC_COUNTING: AtomicBool = AtomicBool::new(false);
    static STEADY_ALLOCS: AtomicUsize = AtomicUsize::new(0);
    static STEADY_BYTES: AtomicUsize = AtomicUsize::new(0);

    #[global_allocator]
    static GLOBAL: CountingAlloc = CountingAlloc {
        inner: EngineAllocator::new(),
    };

    // SAFETY: delegates all allocation operations directly to `EngineAllocator`.
    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if ALLOC_COUNTING.load(Ordering::Relaxed) {
                STEADY_ALLOCS.fetch_add(1, Ordering::Relaxed);
                STEADY_BYTES.fetch_add(layout.size(), Ordering::Relaxed);
            }
            // SAFETY: caller upholds `GlobalAlloc::alloc` contract.
            unsafe { self.inner.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: caller upholds `GlobalAlloc::dealloc` contract.
            unsafe { self.inner.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            if ALLOC_COUNTING.load(Ordering::Relaxed) {
                STEADY_ALLOCS.fetch_add(1, Ordering::Relaxed);
                STEADY_BYTES.fetch_add(new_size, Ordering::Relaxed);
            }
            // SAFETY: caller upholds `GlobalAlloc::realloc` contract.
            unsafe { self.inner.realloc(ptr, layout, new_size) }
        }
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct ProcessorNumber {
        group: u16,
        number: u8,
        reserved: u8,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ThreadEntry32 {
        dw_size: u32,
        cnt_usage: u32,
        th32_thread_id: u32,
        th32_owner_process_id: u32,
        tp_base_pri: i32,
        tp_delta_pri: i32,
        dw_flags: u32,
    }

    const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessorNumberEx(proc_number: *mut ProcessorNumber);
        fn GetCurrentProcessId() -> u32;
        fn CreateToolhelp32Snapshot(flags: u32, process_id: u32) -> isize;
        fn Thread32First(snapshot: isize, entry: *mut ThreadEntry32) -> i32;
        fn Thread32Next(snapshot: isize, entry: *mut ThreadEntry32) -> i32;
        fn CloseHandle(handle: isize) -> i32;
    }

    fn current_processor() -> (u16, u8) {
        let mut p = ProcessorNumber::default();
        // SAFETY: `p` is a valid writable `PROCESSOR_NUMBER` struct.
        unsafe { GetCurrentProcessorNumberEx(&raw mut p) };
        (p.group, p.number)
    }

    fn count_process_threads() -> usize {
        // SAFETY: Toolhelp32 snapshot of threads for the current PID; closed before return.
        unsafe {
            let pid = GetCurrentProcessId();
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == -1 {
                return 0;
            }
            let mut entry = ThreadEntry32 {
                dw_size: size_of::<ThreadEntry32>() as u32,
                cnt_usage: 0,
                th32_thread_id: 0,
                th32_owner_process_id: 0,
                tp_base_pri: 0,
                tp_delta_pri: 0,
                dw_flags: 0,
            };
            let mut count = 0usize;
            if Thread32First(snap, &raw mut entry) != 0 {
                loop {
                    if entry.th32_owner_process_id == pid {
                        count += 1;
                    }
                    if Thread32Next(snap, &raw mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snap);
            count
        }
    }

    /// Lookup table mapping `(group, logical_index)` to `(core_index, llc)` using `CpuTopology`.
    struct CoreMap {
        sets: Vec<CpuSet>,
    }

    impl CoreMap {
        fn new(topology: &CpuTopology) -> Self {
            Self {
                sets: topology.sets().to_vec(),
            }
        }

        fn core_of(&self, group: u16, logical: u8) -> (u8, u8) {
            self.sets
                .iter()
                .find(|s| s.group == group && s.logical_index == logical)
                .map_or((logical, 0), |s| (s.core_index, s.last_level_cache))
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Scenario {
        Light,
        Sponza,
        Stress20k,
        Mixed,
        MixedBg,
    }

    impl Scenario {
        fn parse(s: &str) -> Self {
            match s {
                "light" => Self::Light,
                "sponza" => Self::Sponza,
                "stress20k" => Self::Stress20k,
                "mixed" => Self::Mixed,
                "mixed-bg" => Self::MixedBg,
                other => panic!(
                    "unknown --scenario `{other}` (expected light|sponza|stress20k|mixed|mixed-bg)"
                ),
            }
        }

        fn name(self) -> &'static str {
            match self {
                Self::Light => "light",
                Self::Sponza => "sponza",
                Self::Stress20k => "stress20k",
                Self::Mixed => "mixed",
                Self::MixedBg => "mixed-bg",
            }
        }
    }

    #[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
    #[repr(C)]
    struct Spin(f32);
    pod_component!(Spin);

    #[derive(Debug, Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
    #[repr(C)]
    struct Walk {
        x: f32,
        z: f32,
        radius: f32,
        speed: f32,
        angle: f32,
    }
    pod_component!(Walk);

    struct Character {
        skinned: SkinnedId,
        time: f32,
        pose: Pose,
        model: Vec<Affine3A>,
        palette: Vec<[f32; 12]>,
    }

    /// Looping stereo procedural noise decoder for live audio stream testing (zero disk I/O
    /// variance, exercises the dedicated `engine_audio::stream` decoder thread continuously).
    struct InfiniteNoiseDecoder {
        pos: u64,
        seed: u32,
    }

    impl Decoder for InfiniteNoiseDecoder {
        fn sample_rate(&self) -> u32 {
            48_000
        }

        fn channels(&self) -> u16 {
            2
        }

        fn frames(&self) -> Option<u64> {
            None
        }

        fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
            let frames = out.len() / 2;
            let mut state = self.seed.wrapping_add(self.pos as u32);
            for sample in out.iter_mut().take(frames * 2) {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *sample = ((state >> 8) as f32 / 16_777_216.0 - 0.5) * 0.25;
            }
            self.pos = self.pos.wrapping_add(frames as u64);
            Ok(frames)
        }

        fn seek(&mut self, frame: u64) -> Result<(), DecodeError> {
            self.pos = frame;
            Ok(())
        }
    }

    fn noise_samples(frames: usize, channels: usize) -> Vec<f32> {
        (0..frames * channels)
            .map(|i| ((i as u32).wrapping_mul(2_654_435_761) >> 8) as f32 / 16_777_216.0 - 0.5)
            .collect()
    }

    /// Starts the realistic game audio graph on live WASAPI:
    /// 9 buses (8 categories + reverb send), 26 DSP effects (EQ + compressor per category,
    /// ducking sidechain, reverb, master limiter), 128 spatial/resampled voices + 8 active
    /// streams. Master gain is set to `0.0005` (-66 dB, above `AUDIBLE = 1e-4`) so every voice
    /// and DSP block executes in full while remaining silent on speakers.
    fn start_game_audio(streams: u32) -> (Audio, Output) {
        let mono = Clip::from_interleaved(48_000, 1, &noise_samples(48_000, 1)).unwrap();
        let stereo = Clip::from_interleaved(44_100, 2, &noise_samples(44_100, 2)).unwrap();
        let (mut audio, renderer) = Audio::new(&AudioConfig {
            max_voices: 160,
            max_real_voices: 136,
            stream_buffer_ms: 500,
            ..AudioConfig::default()
        });
        // Keep gain > AUDIBLE (1e-4) so nothing short-circuits, while inaudible (-66 dB).
        audio.set_bus_gain(BusId::MASTER, 0.0005, 0.0);
        let reverb = audio.add_bus("reverb", BusId::MASTER).unwrap();
        audio.add_effect(reverb, Reverb::new(1.8, 0.6)).unwrap();
        let mut categories = Vec::new();
        for i in 0..8 {
            let bus = audio
                .add_bus(&format!("category {i}"), BusId::MASTER)
                .unwrap();
            audio
                .add_effect(bus, Biquad::peak(1_000.0, 1.0, 3.0))
                .unwrap();
            audio.add_effect(bus, Compressor::new(-18.0, 3.0)).unwrap();
            audio
                .add_send(bus, reverb, 0.2, SendTap::PostFader)
                .unwrap();
            categories.push(bus);
        }
        let duck = audio
            .add_effect(categories[0], Compressor::new(-30.0, 6.0))
            .unwrap();
        audio.set_sidechain(duck, Some(categories[1])).unwrap();
        audio.add_effect(BusId::MASTER, Limiter::new(-1.0)).unwrap();

        for i in 0..128usize {
            let angle = i as f32 * 2.399;
            let distance = 4.0 + 30.0 * (i as f32 / 128.0);
            let pos = Vec3::new(angle.cos(), 0.0, angle.sin()) * distance;
            let clip = if i % 4 == 0 { &stereo } else { &mono };
            audio
                .play_with(
                    clip,
                    &PlayParams {
                        bus: categories[i % 8],
                        pitch: 1.0 + (i % 5) as f32 * 0.05,
                        looping: true,
                        gain: 0.02,
                        spatial: Some(Emitter {
                            velocity: Vec3::new(-angle.sin(), 0.0, angle.cos()) * 6.0,
                            ..Emitter::at(pos)
                        }),
                        ..PlayParams::default()
                    },
                )
                .unwrap();
        }
        for s in 0..streams {
            audio
                .play_stream(
                    Box::new(InfiniteNoiseDecoder {
                        pos: 0,
                        seed: 0x9E37_79B9u32.wrapping_mul(s + 1),
                    }),
                    &PlayParams {
                        bus: categories[(s as usize) % 8],
                        looping: false,
                        gain: 0.02,
                        ..PlayParams::default()
                    },
                )
                .unwrap();
        }
        let output = Output::start(renderer, OutputConfig::default()).unwrap();
        (audio, output)
    }

    /// Background load mirroring `engine_app::loading.rs` (`(available_parallelism / 2).clamp(1, 8)`
    /// workers at `BelowNormal` priority) doing steady CPU + cache-touching work while frames run.
    struct BackgroundLoad {
        workers: usize,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
        bg_core_mask: Arc<AtomicU64>,
        bg_smt_hits: Arc<AtomicU64>,
        bg_samples: Arc<AtomicU64>,
        bg_batches: Arc<AtomicU64>,
    }

    impl BackgroundLoad {
        fn start(core_map: Arc<CoreMap>, main_core_packed: Arc<AtomicU32>, workers: usize) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let bg_core_mask = Arc::new(AtomicU64::new(0));
            let bg_smt_hits = Arc::new(AtomicU64::new(0));
            let bg_samples = Arc::new(AtomicU64::new(0));
            let bg_batches = Arc::new(AtomicU64::new(0));

            let s = Arc::clone(&stop);
            let cm = Arc::clone(&core_map);
            let mc = Arc::clone(&main_core_packed);
            let mask = Arc::clone(&bg_core_mask);
            let smt = Arc::clone(&bg_smt_hits);
            let samples = Arc::clone(&bg_samples);
            let batches = Arc::clone(&bg_batches);

            let workers = workers.max(1);
            let handle = std::thread::Builder::new()
                .name(String::from("mt-bg-loader"))
                .spawn(move || {
                    let _ = set_current_thread_priority(ThreadPriority::BelowNormal);
                    let pool = ThreadPool::builder()
                        .workers(workers)
                        .thread_name("mt-bg-compress")
                        .on_thread_start(|_| {
                            let _ = set_current_thread_priority(ThreadPriority::Lowest);
                        })
                        .build()
                        .unwrap();
                    while !s.load(Ordering::Acquire) {
                        pool.scope(|scope| {
                            for chunk_id in 0..workers {
                                let cm = Arc::clone(&cm);
                                let mc = Arc::clone(&mc);
                                let mask = Arc::clone(&mask);
                                let smt = Arc::clone(&smt);
                                let samples = Arc::clone(&samples);
                                let s = Arc::clone(&s);
                                scope.spawn(move || {
                                    engine_profiler::zone!("mt_bench::bg_compress_chunk");
                                    if s.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    let (g, l) = current_processor();
                                    let (core, _) = cm.core_of(g, l);
                                    if core < 64 {
                                        mask.fetch_or(1u64 << core, Ordering::Relaxed);
                                    }
                                    let packed = mc.load(Ordering::Relaxed);
                                    let main_core = (packed & 0xFF) as u8;
                                    let main_logical = ((packed >> 8) & 0xFF) as u8;
                                    if packed != u32::MAX && core == main_core && l != main_logical
                                    {
                                        smt.fetch_add(1, Ordering::Relaxed);
                                    }
                                    samples.fetch_add(1, Ordering::Relaxed);
                                    // Deterministic L2/L3-touching block mix (~1.2 ms per chunk),
                                    // representative of texture block compression / asset decoding.
                                    let mut buf = [0u32; 4096];
                                    let mut acc = 0x1234_5678u32 ^ (chunk_id as u32);
                                    for pass in 0..16u32 {
                                        for (idx, slot) in buf.iter_mut().enumerate() {
                                            acc = acc
                                                .wrapping_mul(1_664_525)
                                                .wrapping_add(1_013_904_223 ^ pass ^ (idx as u32));
                                            *slot = slot.wrapping_add(acc.rotate_left(7));
                                        }
                                    }
                                    std::hint::black_box(buf[0]);
                                });
                            }
                        });
                        batches.fetch_add(1, Ordering::Relaxed);
                    }
                })
                .unwrap();

            Self {
                workers,
                stop,
                handle: Some(handle),
                bg_core_mask,
                bg_smt_hits,
                bg_samples,
                bg_batches,
            }
        }

        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for BackgroundLoad {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    /// Active 3D Jolt physics arena with 512 non-sleeping colliding boxes so Jolt exercises
    /// its multithreaded step (exceeding `single_thread_below = 300`).
    struct PhysicsArena {
        jolt: JoltBackend,
        bodies: Vec<BodyId>,
        tick_index: u64,
    }

    impl PhysicsArena {
        fn new(body_count: usize, jobs: Option<Arc<ThreadPool>>, single_thread_below: u32) -> Self {
            let settings = PhysicsSettings {
                single_thread_below,
                ..PhysicsSettings::default()
            };
            let mut jolt = JoltBackend::new(&settings).unwrap();
            if let Some(pool) = jobs {
                jolt.set_jobs(Some(pool));
            }
            let floor_shape = jolt
                .create_shape(&ShapeDesc::Box {
                    half_extents: Vec3::new(20.0, 0.5, 20.0),
                })
                .unwrap();
            let wall_x = jolt
                .create_shape(&ShapeDesc::Box {
                    half_extents: Vec3::new(0.5, 10.0, 20.0),
                })
                .unwrap();
            let wall_z = jolt
                .create_shape(&ShapeDesc::Box {
                    half_extents: Vec3::new(20.0, 10.0, 0.5),
                })
                .unwrap();
            jolt.create_body(&BodyDesc::fixed(floor_shape, Vec3::new(0.0, -0.5, 0.0)))
                .unwrap();
            jolt.create_body(&BodyDesc::fixed(wall_x, Vec3::new(-12.0, 9.0, 0.0)))
                .unwrap();
            jolt.create_body(&BodyDesc::fixed(wall_x, Vec3::new(12.0, 9.0, 0.0)))
                .unwrap();
            jolt.create_body(&BodyDesc::fixed(wall_z, Vec3::new(0.0, 9.0, -12.0)))
                .unwrap();
            jolt.create_body(&BodyDesc::fixed(wall_z, Vec3::new(0.0, 9.0, 12.0)))
                .unwrap();

            let box_shape = jolt
                .create_shape(&ShapeDesc::Box {
                    half_extents: Vec3::splat(0.35),
                })
                .unwrap();
            let mut bodies = Vec::with_capacity(body_count);
            for i in 0..body_count {
                let gx = (i % 8) as f32;
                let gz = ((i / 8) % 8) as f32;
                let gy = (i / 64) as f32;
                let pos = Vec3::new(
                    -5.25 + gx * 1.5 + (gy * 0.17).sin() * 0.1,
                    1.0 + gy * 1.05,
                    -5.25 + gz * 1.5 + (gy * 0.29).cos() * 0.1,
                );
                let mut desc = BodyDesc::dynamic(box_shape, pos);
                desc.restitution = 0.55;
                desc.allow_sleeping = false;
                desc.linear_velocity = Vec3::new(
                    ((i * 13) % 7) as f32 - 3.0,
                    0.0,
                    ((i * 17) % 7) as f32 - 3.0,
                );
                bodies.push(jolt.create_body(&desc).unwrap());
            }
            jolt.optimize_broad_phase();
            Self {
                jolt,
                bodies,
                tick_index: 0,
            }
        }

        fn step(&mut self, dt: f32) {
            engine_profiler::zone!("mt_bench::physics_step");
            // Periodic deterministic stir so boxes keep colliding energetically throughout.
            if self.tick_index.is_multiple_of(128) && self.tick_index > 0 {
                for (i, &b) in self.bodies.iter().enumerate() {
                    if i % 4 == 0 {
                        let angle = (i as f32) * 0.618 + (self.tick_index as f32) * 0.01;
                        self.jolt.add_impulse(
                            b,
                            Vec3::new(angle.cos() * 120.0, 260.0, angle.sin() * 120.0),
                        );
                    }
                }
            }
            self.jolt.step(dt, 1).unwrap();
            self.tick_index += 1;
        }

        fn hash_into(&self, hasher: &mut StableHasher) {
            for &b in &self.bodies {
                if let Some((p, r)) = self.jolt.transform(b) {
                    for v in [p.x, p.y, p.z, r.x, r.y, r.z, r.w] {
                        hasher.write_u64(u64::from(v.to_bits()));
                    }
                }
            }
        }
    }

    fn test_assets_dir() -> PathBuf {
        std::env::var_os("ENGINE_TEST_ASSETS")
            .map_or_else(|| PathBuf::from("test-assets"), PathBuf::from)
    }

    /// RAII guard for the Vulkan timeline-semaphore latency watcher thread.
    ///
    /// Declared after `Player` so Rust drop order guarantees the thread stops and joins
    /// before `Player::drop` destroys the `VkSemaphore`, even when unwinding from a panic.
    struct TimelineWatcher {
        done: Arc<std::sync::Mutex<Vec<(u64, Instant)>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl TimelineWatcher {
        fn start(player: &Player, capacity: usize) -> Self {
            let device = player.device().raw().clone();
            let timeline = player.frame_timeline();
            let done = Arc::new(std::sync::Mutex::new(Vec::<(u64, Instant)>::with_capacity(
                capacity,
            )));
            let stop = Arc::new(AtomicBool::new(false));
            let (done_t, stop_t) = (Arc::clone(&done), Arc::clone(&stop));
            let handle = std::thread::Builder::new()
                .name(String::from("mt-input-latency"))
                .spawn(move || {
                    // SAFETY: `TimelineWatcher::drop` stops and joins this thread before
                    // `Player` drops and destroys `timeline`.
                    let mut next =
                        unsafe { device.get_semaphore_counter_value(timeline) }.unwrap_or(0) + 1;
                    while !stop_t.load(Ordering::Relaxed) {
                        let semaphores = [timeline];
                        let values = [next];
                        let info = vk::SemaphoreWaitInfo::default()
                            .semaphores(&semaphores)
                            .values(&values);
                        // SAFETY: valid wait on live semaphore owned by `Player`.
                        if unsafe { device.wait_semaphores(&info, 50_000_000) }.is_ok() {
                            let now = Instant::now();
                            // SAFETY: valid counter query on live semaphore.
                            let reached = unsafe { device.get_semaphore_counter_value(timeline) }
                                .unwrap_or(next)
                                .max(next);
                            if let Ok(mut guard) = done_t.lock() {
                                guard.extend((next..=reached).map(|n| (n, now)));
                            }
                            next = reached + 1;
                        }
                    }
                })
                .unwrap();
            Self {
                done,
                stop,
                handle: Some(handle),
            }
        }

        fn finish(mut self) -> std::collections::HashMap<u64, Instant> {
            self.stop_and_join();
            self.done.lock().unwrap().iter().copied().collect()
        }

        fn stop_and_join(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    impl Drop for TimelineWatcher {
        fn drop(&mut self) {
            self.stop_and_join();
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum NavMode {
        Sync,
        Async,
    }

    struct NavWorkload {
        mesh: NavMesh,
        mode: NavMode,
        queue: Option<NavPathQueue>,
        jobs: Option<Arc<ThreadPool>>,
        in_flight: Vec<PathTicket>,
        pairs: Vec<(Vec3, Vec3)>,
        queries_per_frame: usize,
        corners: Vec<Vec3>,
        cursor: usize,
        completed: u64,
        last_corner_hash: u64,
        max_queue_depth: usize,
    }

    impl NavWorkload {
        fn build_sponza(assets_dir: &Path, queries_per_frame: usize) -> Result<Self, String> {
            let gltf = assets_dir.join("Sponza/Sponza.gltf");
            let bytes = std::fs::read(&gltf).map_err(|e| {
                format!(
                    "required Sponza glTF missing at {} (set ENGINE_TEST_ASSETS): {e}",
                    gltf.display()
                )
            })?;
            let scene = import_gltf(&bytes, gltf.parent())
                .map_err(|e| format!("failed to import {}: {e}", gltf.display()))?;
            let instances: Vec<(u32, u32)> =
                (0..scene.nodes.len() as u32).map(|i| (i, 1)).collect();
            let (colliders, bodies, _) =
                cook_colliders(&scene, &instances, &scene.collider_rules, None, None);
            let (vertices, triangles) = level_triangles(&colliders, &bodies);
            let (lo, hi) = vertices.iter().fold(
                (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)),
                |(lo, hi), &v| (lo.min(v), hi.max(v)),
            );
            let jobs = ThreadPool::builder().workers(4).build().unwrap();
            let data = bake(&vertices, &triangles, &BakeSettings::default(), Some(&jobs))
                .map_err(|e| format!("failed to bake Sponza navmesh: {e}"))?;
            let mesh = NavMesh::new(&data)
                .map_err(|e| format!("failed to load baked Sponza navmesh: {e}"))?;
            let extent = engine_nav::DEFAULT_EXTENT;
            // Generate 256 valid deterministic start/goal pairs along the Sponza courtyard.
            let mut valid_pts = Vec::new();
            for ix in 0..32 {
                for iz in 0..8 {
                    let fx = (ix as f32 + 0.5) / 32.0;
                    let fz = (iz as f32 + 0.5) / 8.0;
                    let probe = Vec3::new(
                        lo.x * 0.7 + (hi.x - lo.x) * 0.7 * fx,
                        0.4,
                        lo.z * 0.4 + (hi.z - lo.z) * 0.4 * fz,
                    );
                    if let Some(p) = mesh.nearest(probe, extent) {
                        valid_pts.push(p);
                    }
                }
            }
            if valid_pts.len() < 4 {
                return Err(format!(
                    "Sponza navmesh yielded only {} walkable probe points (need >= 4)",
                    valid_pts.len()
                ));
            }
            let mut pairs = Vec::with_capacity(256);
            let n = valid_pts.len();
            for i in 0..256 {
                let a = valid_pts[(i * 7) % n];
                let b = valid_pts[(i * 7 + n / 2 + (i % 11)) % n];
                pairs.push((a, b));
            }
            Ok(Self {
                mesh,
                mode: NavMode::Sync,
                queue: None,
                jobs: None,
                in_flight: Vec::new(),
                pairs,
                queries_per_frame,
                corners: Vec::with_capacity(64),
                cursor: 0,
                completed: 0,
                last_corner_hash: 0,
                max_queue_depth: 0,
            })
        }

        fn enable_async(&mut self, jobs: Arc<ThreadPool>) {
            let mut q = NavPathQueue::new(NavPathQueueConfig {
                max_requests: (self.queries_per_frame * 4).max(256),
                batch_per_tick: self.queries_per_frame.max(1),
                max_result_bytes: 4 * 1024 * 1024,
                result_ttl_ticks: 120,
            });
            q.sync_mesh(Some(&self.mesh), Some(&jobs)).unwrap();
            self.in_flight.reserve(self.queries_per_frame);
            self.mode = NavMode::Async;
            self.queue = Some(q);
            self.jobs = Some(jobs);
        }

        /// Measures standalone synchronous Detour burst costs for 1, 10, 100, 500, 1000 queries
        /// (MT-1 / MT-5 baseline). Returns `(batch, reps, p50_us, p99_us)`.
        fn benchmark_bursts(&mut self) -> Vec<(usize, usize, f64, f64)> {
            let extent = engine_nav::DEFAULT_EXTENT;
            let mut results = Vec::new();
            for &batch in &[1usize, 10, 100, 500, 1000] {
                // Warmup
                for i in 0..batch.min(32) {
                    let (a, b) = self.pairs[i % self.pairs.len()];
                    let _ = self.mesh.path(a, b, extent, &mut self.corners);
                }
                let reps = if batch <= 10 {
                    200
                } else if batch <= 100 {
                    40
                } else {
                    10
                };
                let mut samples = Vec::with_capacity(reps);
                for r in 0..reps {
                    let t0 = Instant::now();
                    for i in 0..batch {
                        let (a, b) = self.pairs[(r * 13 + i) % self.pairs.len()];
                        let status = self.mesh.path(a, b, extent, &mut self.corners);
                        std::hint::black_box((status, self.corners.len()));
                    }
                    samples.push(t0.elapsed().as_secs_f64() * 1e6);
                }
                samples.sort_by(f64::total_cmp);
                let p50 = samples[samples.len() / 2];
                let p99 = samples[(samples.len() * 99 / 100).min(samples.len() - 1)];
                results.push((batch, reps, p50, p99));
            }
            results
        }

        /// Runs `queries_per_frame` paths (sync or MT-5 async queue on `Player::jobs`);
        /// returns total µs spent.
        fn run_frame_queries(&mut self) -> f64 {
            engine_profiler::zone!("mt_bench::nav_queries");
            if self.mode == NavMode::Async
                && let (Some(queue), Some(jobs)) = (&mut self.queue, &self.jobs)
            {
                let t0 = Instant::now();
                let mut h = StableHasher::new();
                queue.step_tick(Some(jobs));
                for ticket in self.in_flight.drain(..) {
                    let res = queue.poll(ticket, &mut self.corners);
                    h.write_u64(res as u64);
                    h.write_u64(self.corners.len() as u64);
                    if matches!(res, PollResult::Complete | PollResult::Partial) {
                        for c in &self.corners {
                            h.write_u64(u64::from(c.x.to_bits()));
                            h.write_u64(u64::from(c.y.to_bits()));
                            h.write_u64(u64::from(c.z.to_bits()));
                        }
                    }
                    self.completed += 1;
                }
                for _ in 0..self.queries_per_frame {
                    let (a, b) = self.pairs[self.cursor % self.pairs.len()];
                    self.cursor = self.cursor.wrapping_add(1);
                    if let Ok(ticket) = queue.submit(PathRequest::new(a, b)) {
                        self.in_flight.push(ticket);
                    }
                }
                self.max_queue_depth = self.max_queue_depth.max(queue.pending_len());
                self.last_corner_hash = h.finish() as u64;
                return t0.elapsed().as_secs_f64() * 1e6;
            }
            let extent = engine_nav::DEFAULT_EXTENT;
            let t0 = Instant::now();
            let mut h = StableHasher::new();
            for _ in 0..self.queries_per_frame {
                let (a, b) = self.pairs[self.cursor % self.pairs.len()];
                self.cursor = self.cursor.wrapping_add(1);
                let st = self.mesh.path(a, b, extent, &mut self.corners);
                if st != PathStatus::None {
                    self.completed += 1;
                }
                h.write_u64(self.corners.len() as u64);
                if let Some(&last) = self.corners.last() {
                    h.write_u64(u64::from(last.x.to_bits()));
                    h.write_u64(u64::from(last.z.to_bits()));
                }
            }
            self.last_corner_hash = h.finish() as u64;
            t0.elapsed().as_secs_f64() * 1e6
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum UploadStressMode {
        None,
        WcMemcpy,
        WcAvx2Nt,
        WbMemcpy,
        WbAvx2Nt,
    }

    impl UploadStressMode {
        fn parse(s: &str) -> Self {
            match s {
                "none" => Self::None,
                "wc-memcpy" => Self::WcMemcpy,
                "wc-avx2-nt" => Self::WcAvx2Nt,
                "wb-memcpy" => Self::WbMemcpy,
                "wb-avx2-nt" => Self::WbAvx2Nt,
                other => panic!(
                    "unknown --upload-stress `{other}` (expected none|wc-memcpy|wc-avx2-nt|wb-memcpy|wb-avx2-nt)"
                ),
            }
        }

        fn name(self) -> &'static str {
            match self {
                Self::None => "none",
                Self::WcMemcpy => "wc-memcpy",
                Self::WcAvx2Nt => "wc-avx2-nt",
                Self::WbMemcpy => "wb-memcpy",
                Self::WbAvx2Nt => "wb-avx2-nt",
            }
        }

        fn location(self) -> MemoryLocation {
            match self {
                Self::WcMemcpy | Self::WcAvx2Nt => MemoryLocation::Upload,
                Self::WbMemcpy | Self::WbAvx2Nt | Self::None => MemoryLocation::Streaming,
            }
        }

        fn is_nt(self) -> bool {
            matches!(self, Self::WcAvx2Nt | Self::WbAvx2Nt)
        }
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn copy_avx2_nt_chunk(mut dst: *mut u8, mut src: *const u8, mut len: usize) {
        use core::arch::x86_64::*;
        if len < 128 {
            // SAFETY: caller guarantees disjoint valid buffers of `len` bytes.
            unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
            return;
        }
        let misalign = (dst as usize) & 31;
        if misalign != 0 {
            let head = 32 - misalign;
            // SAFETY: `head <= 31 < len`.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, head);
                dst = dst.add(head);
                src = src.add(head);
            }
            len -= head;
        }
        // SAFETY: `dst` is 32-byte aligned; loop stays strictly within `len`.
        unsafe {
            while len >= 128 {
                let v0 = _mm256_loadu_si256(src.cast::<__m256i>());
                let v1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
                let v2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
                let v3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v0);
                _mm256_stream_si256(dst.add(32).cast::<__m256i>(), v1);
                _mm256_stream_si256(dst.add(64).cast::<__m256i>(), v2);
                _mm256_stream_si256(dst.add(96).cast::<__m256i>(), v3);
                src = src.add(128);
                dst = dst.add(128);
                len -= 128;
            }
            while len >= 32 {
                let v = _mm256_loadu_si256(src.cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v);
                src = src.add(32);
                dst = dst.add(32);
                len -= 32;
            }
            if len > 0 {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
            _mm_sfence();
        }
    }

    struct UploadStress {
        mode: UploadStressMode,
        src: Vec<u8>,
        src_off: usize,
        buffer: vk::Buffer,
        allocation: Option<Allocation>,
        total_bytes: usize,
        chunk_bytes: usize,
        frame_counter: usize,
    }

    impl UploadStress {
        fn new(
            mode: UploadStressMode,
            allocator: &mut engine_rhi::Allocator,
            total_mib: usize,
            chunk_kib: usize,
        ) -> Self {
            let total_bytes = (total_mib.max(1)) << 20;
            let chunk_bytes = (chunk_kib.max(16) << 10).min(total_bytes);
            let mut src = vec![0u8; total_bytes + 64];
            for (i, b) in src.iter_mut().enumerate() {
                *b = ((i.wrapping_mul(31)) ^ (i >> 7)) as u8;
            }
            let src_off = (64 - (src.as_ptr() as usize & 63)) & 63;
            let (buffer, allocation) = allocator
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(total_bytes as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                    mode.location(),
                )
                .unwrap();
            Self {
                mode,
                src,
                src_off,
                buffer,
                allocation: Some(allocation),
                total_bytes,
                chunk_bytes,
                frame_counter: 0,
            }
        }

        fn run_frame(&mut self) -> f64 {
            let Some(alloc) = self.allocation.as_mut() else {
                return 0.0;
            };
            let Some(mapped) = alloc.mapped_slice_mut() else {
                return 0.0;
            };
            let dst_base = mapped.as_mut_ptr();
            // SAFETY: `src` has `total_bytes + 64` bytes, `src_off < 64`.
            let src_base = unsafe { self.src.as_ptr().add(self.src_off) };
            let use_nt = self.mode.is_nt() && is_x86_feature_detected!("avx2");
            let t0 = Instant::now();
            let mut off = 0usize;
            while off < self.total_bytes {
                let len = self.chunk_bytes.min(self.total_bytes - off);
                // SAFETY: disjoint buffers, `off + len <= total_bytes`.
                unsafe {
                    if use_nt {
                        copy_avx2_nt_chunk(dst_base.add(off), src_base.add(off), len);
                    } else {
                        core::ptr::copy_nonoverlapping(src_base.add(off), dst_base.add(off), len);
                    }
                }
                off += len;
            }
            self.frame_counter = self.frame_counter.wrapping_add(1);
            std::hint::black_box(self.frame_counter);
            t0.elapsed().as_secs_f64() * 1e6
        }

        fn destroy(mut self, allocator: &mut engine_rhi::Allocator) {
            if let Some(alloc) = self.allocation.take() {
                // SAFETY: never submitted to GPU.
                unsafe { allocator.destroy_buffer(self.buffer, alloc) };
            }
        }
    }

    #[derive(Debug, Clone, Copy, Default)]
    struct FrameSample {
        sleep: f64,
        wait: f64,
        acquire: f64,
        simulate: f64,
        physics: f64,
        nav: f64,
        upload_stress: f64,
        propagate: f64,
        extract: f64,
        interpolate: f64,
        animate: f64,
        streaming: f64,
        pools: f64,
        upload: f64,
        compose: f64,
        execute: f64,
        submit: f64,
        present: f64,
        cpu: f64,
        interval: f64,
        gpu: f64,
        number: u64,
        input: Option<Instant>,
    }

    fn percentile(values: &[f64], p: f64) -> f64 {
        if values.is_empty() {
            return 0.0;
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(f64::total_cmp);
        let idx = ((sorted.len() - 1) as f64 * p.clamp(0.0, 1.0)).round() as usize;
        sorted[idx.min(sorted.len() - 1)]
    }

    fn spawn_sponza_lights(world: &mut World) -> usize {
        for k in 0..5 {
            let position = Vec3::new(
                -6.0 + 4.0 * k as f32,
                1.4,
                if k % 2 == 0 { 2.2 } else { -2.2 },
            );
            world.spawn((
                GlobalTransform(Affine3A::from_translation(position)),
                PointLight::new(Vec3::new(24.0, 15.0, 8.0), 8.0).with_shadow(),
            ));
        }
        for x in [-2.0, 6.0] {
            let down = Quat::from_rotation_arc(Vec3::NEG_Z, Vec3::new(0.15, -1.0, 0.1).normalize());
            world.spawn((
                GlobalTransform(Affine3A::from_rotation_translation(
                    down,
                    Vec3::new(x, 7.0, 0.0),
                )),
                SpotLight::new(Vec3::new(90.0, 100.0, 140.0), 12.0, 0.4, 0.65).with_shadow(),
            ));
        }
        7
    }

    fn camera_at(t: f32, min: Vec3, max: Vec3) -> (Vec3, Quat) {
        let size = max - min;
        let center = (min + max) * 0.5;
        let leg = (t / 15.0) % 2.0;
        let u = if leg < 1.0 { leg } else { 2.0 - leg };
        let x = min.x + size.x * (0.15 + 0.7 * u);
        let y = min.y + size.y * 0.2 + (t * 0.6).sin() * 0.25;
        let z = center.z + (t * 0.4).sin() * size.z * 0.08;
        let eye = Vec3::new(x, y, z);
        let forward = if leg < 1.0 { Vec3::X } else { Vec3::NEG_X };
        let look = eye + forward * 4.0 + Vec3::new(0.0, 0.15, (t * 0.5).cos() * 0.6);
        (eye, look_rotation(eye, look, Vec3::Y))
    }

    struct MtGame {
        spins: QueryState<(&'static mut Transform, &'static Spin)>,
        walkers: QueryState<(&'static mut Transform, &'static mut Walk)>,
        camera: Entity,
        min: Vec3,
        max: Vec3,
        game_time: f64,
        frame_time: f64,
        characters: Vec<Character>,
        fox: Option<(CookedSkin, Vec<Affine3A>)>,
        physics: Option<PhysicsArena>,
        nav: Option<NavWorkload>,
        upload_stress: Option<UploadStress>,
        last_physics_us: f64,
        last_nav_us: f64,
        last_upload_stress_us: f64,
        core_map: Arc<CoreMap>,
        main_core_packed: Arc<AtomicU32>,
        worker_core_mask: Arc<AtomicU64>,
        worker_logical_mask: Arc<AtomicU64>,
        worker_smt_hits: Arc<AtomicU64>,
        worker_samples: Arc<AtomicU64>,
        sampling_active: bool,
    }

    impl Game for MtGame {
        fn tick(&mut self, world: &mut World, dt: f32) {
            self.spins.for_each(world, |(t, spin)| {
                t.rotation *= Quat::from_rotation_y(spin.0 * dt);
            });
            self.walkers.for_each(world, |(t, walk)| {
                walk.angle += walk.speed * dt;
                let (sin, cos) = walk.angle.sin_cos();
                t.translation.x = walk.x + walk.radius * cos;
                t.translation.z = walk.z + walk.radius * sin;
                t.rotation = Quat::from_rotation_y(-walk.angle);
            });
            if let Some(physics) = &mut self.physics {
                let t0 = Instant::now();
                physics.step(dt);
                self.last_physics_us += t0.elapsed().as_secs_f64() * 1e6;
            }
        }

        fn present(&mut self, world: &mut World, _alpha: f32) {
            self.game_time += self.frame_time;
            let (eye, rotation) = camera_at(self.game_time as f32, self.min, self.max);
            if let Some(t) = world.get_mut::<Transform>(self.camera) {
                t.translation = eye;
                t.rotation = rotation;
            }
            if let Some(nav) = &mut self.nav {
                self.last_nav_us = nav.run_frame_queries();
            }
            if let Some(stress) = &mut self.upload_stress {
                self.last_upload_stress_us = stress.run_frame();
            }
        }

        fn animate(&mut self, parts: &mut FrameParts<'_>, dt: f32) {
            let Some((skin, inverse_bind)) = self.fox.as_ref() else {
                return;
            };
            let clip = &skin.clips[1 % skin.clips.len()];
            let duration = clip.duration().max(1e-3);
            let sample = self.sampling_active;
            let cm = &self.core_map;
            let main_packed = self.main_core_packed.load(Ordering::Relaxed);
            let main_core = (main_packed & 0xFF) as u8;
            let main_logical = ((main_packed >> 8) & 0xFF) as u8;
            let w_core = &self.worker_core_mask;
            let w_log = &self.worker_logical_mask;
            let w_smt = &self.worker_smt_hits;
            let w_cnt = &self.worker_samples;
            for_each_parallel(parts.jobs, &mut self.characters, 4, |c| {
                if sample {
                    let (g, l) = current_processor();
                    let (core, _) = cm.core_of(g, l);
                    if core < 64 {
                        w_core.fetch_or(1u64 << core, Ordering::Relaxed);
                    }
                    if l < 64 {
                        w_log.fetch_or(1u64 << l, Ordering::Relaxed);
                    }
                    if main_packed != u32::MAX && core == main_core && l != main_logical {
                        w_smt.fetch_add(1, Ordering::Relaxed);
                    }
                    w_cnt.fetch_add(1, Ordering::Relaxed);
                }
                c.time = (c.time + dt) % duration;
                clip.sample(c.time, skin.skeleton.rest(), &mut c.pose);
                local_to_model(&skin.skeleton, &c.pose, &Affine3A::IDENTITY, &mut c.model);
                skinning_matrices(&c.model, &skin.joints, inverse_bind, &mut c.palette);
            });
            for c in &self.characters {
                parts.skinning.set_palette(c.skinned, &c.palette);
            }
        }
    }

    fn print_audio_row(
        label: &str,
        period_us: f64,
        stats: &engine_audio::output::OutputStats,
        stream_underruns: u64,
    ) {
        let r_p50 = stats.render.percentile_us(0.5);
        let r_p95 = stats.render.percentile_us(0.95);
        let r_p99 = stats.render.percentile_us(0.99);
        let r_max = stats.render.max_us();
        let i_p50 = stats.interval.percentile_us(0.5);
        let i_p95 = stats.interval.percentile_us(0.95);
        let i_p99 = stats.interval.percentile_us(0.99);
        let i_max = stats.interval.max_us();
        println!(
            "| {label} | {} | {r_p50} / {r_p95} / {r_p99} / {r_max} ({:.1}% / {:.1}%) | {i_p50} / {i_p95} / {i_p99} / {i_max} | {} | {} | {stream_underruns} |",
            stats.callbacks,
            r_p99 as f64 / period_us * 100.0,
            r_max as f64 / period_us * 100.0,
            stats.late_wakes,
            stats.empty_wakes,
        );
    }

    pub(crate) fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let flag = |name: &str| args.iter().any(|a| a == name);
        let option = |name: &str| {
            args.iter()
                .position(|a| a == name)
                .and_then(|i| args.get(i + 1))
                .map(String::as_str)
        };
        let number = |name: &str, default: usize| {
            option(name).and_then(|v| v.parse().ok()).unwrap_or(default)
        };

        let scenario = Scenario::parse(option("--scenario").unwrap_or("mixed"));
        let frames_to_run = number("--frames", 720);
        let pack_path = option("--pack")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("target/audit/sponza.pack"));
        let nav_queries = number("--nav-queries", 64);
        let nav_mode = option("--nav-mode").unwrap_or("sync");
        let physics_bodies = number("--physics-bodies", 512);
        let jolt_pool = option("--jolt-pool").unwrap_or("engine");
        let jolt_st_below = number("--jolt-st-below", 300) as u32;
        let bg_workers_arg = number("--bg-workers", 0);
        let upload_stress_mode =
            UploadStressMode::parse(option("--upload-stress").unwrap_or("none"));
        let upload_mib = number("--upload-mib", 16);
        let upload_chunk_kib = number("--upload-chunk-kib", 1024);
        let sim_cores = number("--sim-cores", 0);
        let sim_smt = number("--sim-smt", 2).clamp(1, 2);
        let duration_secs = number("--duration-secs", 0) as u64;
        let with_audio = !flag("--no-audio");
        let uncapped = option("--cap") == Some("off");
        let audio_idle_ms = number("--audio-idle-ms", 1500) as u64;
        let dt = 1.0 / number("--fps", 60).max(1) as f64;

        let full_topology = CpuTopology::query().unwrap();
        let mut sim_note = String::new();
        if sim_cores > 0 {
            let mut cores: std::collections::BTreeMap<(u16, u8), Vec<u32>> =
                std::collections::BTreeMap::new();
            for s in full_topology.sets() {
                cores.entry((s.group, s.core_index)).or_default().push(s.id);
            }
            let mut selected = Vec::new();
            for (_, ids) in cores.into_iter().take(sim_cores) {
                selected.extend(ids.into_iter().take(sim_smt));
            }
            set_process_default_cpu_sets(&selected).unwrap();
            sim_note = format!(
                " | **Process CPU Set simulation:** `{sim_cores}C/{}T` (Ryzen 7 7700 single-LLC simulation)",
                selected.len()
            );
        }
        let topology = CpuTopology::query().unwrap();
        let avail_topology = topology.available_for_process();
        let core_map = Arc::new(CoreMap::new(&topology));

        println!("## MT-1 Baseline — Scenario `{}`\n", scenario.name());
        println!(
            "CPU topology: {} | Available: {} | Tracy compiled: `{}`{sim_note}\n",
            topology.summary(),
            avail_topology.summary(),
            engine_profiler::ENABLED
        );
        // Print exact logical -> (core, LLC, class) map once for SMT/cache analysis.
        let topo_pairs: Vec<String> = topology
            .sets()
            .iter()
            .map(|s| {
                format!(
                    "L{}→C{}(LLC{},E{})",
                    s.logical_index, s.core_index, s.last_level_cache, s.efficiency_class
                )
            })
            .collect();
        println!("Topology map: `{}`\n", topo_pairs.join(", "));

        // 1. Optional idle-CPU audio baseline before starting the engine/renderer.
        let idle_audio = if with_audio && audio_idle_ms > 0 {
            let (audio, mut output) = start_game_audio(8);
            let info = output.info().clone();
            let timer = engine_platform::time::HighResTimer::new().unwrap();
            let _ = timer.sleep(Duration::from_millis(audio_idle_ms));
            let stats = output.stats();
            let su = audio.stream_underruns();
            drop(output);
            drop(audio);
            Some((info, stats, su))
        } else {
            None
        };

        let assets_dir = test_assets_dir();
        let use_pack = scenario != Scenario::Light;
        if use_pack && !pack_path.is_file() {
            panic!(
                "mt_bench: required scene pack missing at {} (pass --pack <path>)",
                pack_path.display()
            );
        }

        // 2. Standalone navigation burst scaling (1 / 10 / 100 / 500 / 1000) for mixed scenarios.
        let mut nav_workload = if matches!(scenario, Scenario::Mixed | Scenario::MixedBg) {
            Some(
                NavWorkload::build_sponza(&assets_dir, nav_queries)
                    .unwrap_or_else(|e| panic!("mt_bench: {e}")),
            )
        } else {
            None
        };
        let nav_bursts = nav_workload.as_mut().map(NavWorkload::benchmark_bursts);

        let movers: usize = match scenario {
            Scenario::Light => 16,
            Scenario::Sponza | Scenario::Mixed | Scenario::MixedBg => 2000,
            Scenario::Stress20k => 20_000,
        };
        let character_count = match scenario {
            Scenario::Light => 0,
            _ => 64,
        };

        // Cook Fox concurrently while Player starts (same as flight.rs); fail fast if missing.
        let fox_assets = assets_dir.clone();
        let fox_thread = std::thread::Builder::new()
            .name(String::from("mt-fox-cook"))
            .spawn(move || -> Result<Option<_>, String> {
                if character_count == 0 {
                    return Ok(None);
                }
                let jobs = ThreadPool::builder().build().unwrap();
                let fox_path = fox_assets.join("Fox/Fox.gltf");
                let path = fox_path.canonicalize().map_err(|e| {
                    format!(
                        "required Fox glTF missing at {} (set ENGINE_TEST_ASSETS): {e}",
                        fox_path.display()
                    )
                })?;
                let bytes = std::fs::read(&path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                let dir = path.parent();
                let scene = import_gltf(&bytes, dir)
                    .map_err(|e| format!("failed to import {}: {e}", path.display()))?;
                let cache_dir = path
                    .parent()
                    .ok_or_else(|| String::from("Fox path has no parent directory"))?
                    .join("../.ddc");
                let cache = DerivedDataCache::new(cache_dir)
                    .map_err(|e| format!("failed to open derived data cache: {e}"))?;
                let (cooked, _) =
                    cook_scene(&scene, dir, Some(&cache), &jobs, &CookSettings::default())
                        .map_err(|e| format!("failed to cook Fox: {e}"))?;
                Ok(Some(cooked))
            })
            .unwrap();

        let settings = PlayerSettings {
            title: format!("mt_bench ({})", scenario.name()),
            pack: use_pack.then_some(pack_path.clone()),
            window: Window::Windowed {
                width: 1920,
                height: 1080,
            },
            vsync: false,
            low_latency: LowLatency::On,
            frame_cap: if uncapped {
                engine_app::FrameCap::Uncapped
            } else {
                engine_app::FrameCap::Display
            },
            pipeline_cache: option("--pipeline-cache").map(|p| Some(PathBuf::from(p))),
            ..PlayerSettings::default()
        };
        let mut player = Player::new(&settings).unwrap_or_else(|e| panic!("{e}"));
        player.set_frame_time(Some(dt));
        let fox = fox_thread
            .join()
            .expect("mt-fox-cook thread panicked")
            .unwrap_or_else(|e| panic!("mt_bench: {e}"));

        let adapter_name = player.device().adapter().summary();
        let extent = player.extent();
        let (min, max) = if use_pack {
            player.scene_info().bounds
        } else {
            (Vec3::new(-10.0, 0.0, -10.0), Vec3::new(10.0, 6.0, 10.0))
        };
        let size = max - min;
        let mut characters: Vec<Character> = Vec::new();
        let mut fox_skin = None;
        let mut upload_stress: Option<UploadStress> = None;

        {
            let setup = player.setup();
            if upload_stress_mode != UploadStressMode::None {
                upload_stress = Some(UploadStress::new(
                    upload_stress_mode,
                    &mut *setup.allocator,
                    upload_mib,
                    upload_chunk_kib,
                ));
            }
            let cube_mesh = setup.geometry.add_mesh(&cube().as_data()).unwrap();
            let paints: Vec<_> = (0..16)
                .map(|k| {
                    let h = k as f32 / 16.0;
                    setup.materials.add(MaterialDesc::solid(
                        [0.3 + 0.6 * h, 0.55, 0.9 - 0.6 * h],
                        0.0,
                        0.5,
                    ))
                })
                .collect();
            let world = setup.world;
            if scenario == Scenario::Light {
                for i in 0..16 {
                    let x = -6.0 + (i % 4) as f32 * 4.0;
                    let z = -6.0 + (i / 4) as f32 * 4.0;
                    world.spawn((
                        Transform::from_xyz(x, 0.5, z).with_scale(Vec3::splat(0.8)),
                        GlobalTransform::IDENTITY,
                        MeshRenderer::new(cube_mesh, paints[i % paints.len()]),
                    ));
                    world.spawn((
                        Transform::from_xyz(x, 2.2, z).with_scale(Vec3::splat(0.5)),
                        GlobalTransform::IDENTITY,
                        MeshRenderer::new(cube_mesh, paints[(i + 5) % paints.len()]),
                        Spin(1.0 + (i % 4) as f32 * 0.4),
                    ));
                }
            } else {
                let hierarchies = movers.div_ceil(10);
                for s in 0..hierarchies {
                    let f = (s as f32 + 0.5) / hierarchies as f32;
                    let root = world.spawn((
                        Transform::from_xyz(
                            min.x + size.x * (0.1 + 0.8 * f),
                            min.y + size.y * (0.1 + 0.25 * ((s * 7) % 10) as f32 / 10.0),
                            min.z + size.z * (0.3 + 0.4 * ((s * 3) % 10) as f32 / 10.0),
                        )
                        .with_scale(Vec3::splat(0.25)),
                        GlobalTransform::IDENTITY,
                        MeshRenderer::new(cube_mesh, paints[s % paints.len()]),
                        Spin(0.5 + (s % 5) as f32 * 0.3),
                    ));
                    for c in 0..9 {
                        let a = c as f32 * 0.7;
                        let child = world.spawn((
                            Transform::from_xyz(a.cos() * 2.0, 0.6 * c as f32, a.sin() * 2.0)
                                .with_scale(Vec3::splat(0.6)),
                            GlobalTransform::IDENTITY,
                            MeshRenderer::new(cube_mesh, paints[(s + c) % paints.len()]),
                        ));
                        world.set_parent(child, Some(root)).unwrap();
                    }
                }
            }

            if let Some(mut cooked) = fox {
                let ids: Vec<TextureId> = std::mem::take(&mut cooked.textures)
                    .into_iter()
                    .map(|t| {
                        setup
                            .textures
                            .add(
                                setup.device,
                                &mut *setup.allocator,
                                TextureLevels {
                                    width: t.width,
                                    height: t.height,
                                    format: texture_format(t.format),
                                    levels: t.levels,
                                },
                            )
                            .unwrap()
                    })
                    .collect();
                let fox_material = setup
                    .materials
                    .add(material_desc(&cooked.materials[0], &ids));
                let instance = cooked.instances.iter().find(|i| i.skin.is_some()).unwrap();
                let mesh = &cooked.meshes[instance.mesh as usize];
                let skin = cooked.skins.swap_remove(instance.skin.unwrap() as usize);
                let source = setup
                    .skinning
                    .add_skin(&SkinnedMeshData {
                        mesh: MeshData {
                            positions: &mesh.positions,
                            normals: &mesh.normals,
                            tangents: &mesh.tangents,
                            uvs: &mesh.uvs,
                            indices: &mesh.indices,
                            meshlets: &[],
                        },
                        joints: &mesh.joints,
                        weights: &mesh.weights,
                        joint_count: skin.joints.len() as u16,
                    })
                    .unwrap();
                for k in 0..character_count {
                    let (skinned, drawn) = setup
                        .skinning
                        .add_instance(source, &mut *setup.geometry)
                        .unwrap();
                    let f = (k as f32 + 0.5) / character_count as f32;
                    let walk = Walk {
                        x: min.x + size.x * (0.15 + 0.7 * f),
                        z: min.z + size.z * (0.35 + 0.3 * ((k * 5) % 7) as f32 / 7.0),
                        radius: 0.8 + (k % 3) as f32 * 0.4,
                        speed: 0.6 + (k % 4) as f32 * 0.15,
                        angle: k as f32,
                    };
                    world.spawn((
                        Transform::from_xyz(walk.x, min.y, walk.z).with_scale(Vec3::splat(0.012)),
                        GlobalTransform::IDENTITY,
                        MeshRenderer::new(drawn, fox_material),
                        SkinnedMesh { id: skinned },
                        walk,
                    ));
                    let n = skin.skeleton.joint_count();
                    characters.push(Character {
                        skinned,
                        time: k as f32 * 0.37,
                        pose: skin.skeleton.rest().clone(),
                        model: vec![Affine3A::IDENTITY; n],
                        palette: vec![[0.0; 12]; skin.joints.len()],
                    });
                }
                let inverse_bind: Vec<Affine3A> = skin
                    .inverse_bind
                    .iter()
                    .map(|m| Affine3A::from_mat4(Mat4::from_cols_array(m)))
                    .collect();
                fox_skin = Some((skin, inverse_bind));
            }
        }

        let (eye, rotation) = camera_at(0.0, min, max);
        let cam_comp = player.camera(70f32.to_radians(), 0.05, size.length().max(20.0) * 2.0);
        let camera = player.world_mut().spawn((
            Transform::from_translation(eye).with_rotation(rotation),
            cam_comp,
        ));
        let world = player.world_mut();
        if scenario != Scenario::Light {
            spawn_sponza_lights(world);
        }
        world.spawn((
            GlobalTransform(Affine3A::from_rotation_translation(
                Quat::from_rotation_arc(Vec3::NEG_Z, Vec3::new(-0.3, -1.0, -0.2).normalize()),
                Vec3::ZERO,
            )),
            Sun {
                color: Vec3::splat(3.0),
                ambient: Vec3::splat(0.08),
            },
        ));

        let physics = if matches!(scenario, Scenario::Mixed | Scenario::MixedBg) {
            let jobs = match jolt_pool {
                "own" => None,
                _ => Some(Arc::clone(player.jobs())),
            };
            Some(PhysicsArena::new(physics_bodies, jobs, jolt_st_below))
        } else {
            None
        };
        let mut nav_workload = nav_workload;
        if nav_mode == "async"
            && let Some(n) = nav_workload.as_mut()
        {
            n.enable_async(Arc::clone(player.jobs()));
        }

        let main_core_packed = Arc::new(AtomicU32::new(u32::MAX));
        let worker_core_mask = Arc::new(AtomicU64::new(0));
        let worker_logical_mask = Arc::new(AtomicU64::new(0));
        let worker_smt_hits = Arc::new(AtomicU64::new(0));
        let worker_samples = Arc::new(AtomicU64::new(0));

        let mut game = {
            let world = player.world_mut();
            MtGame {
                spins: QueryState::new(world),
                walkers: QueryState::new(world),
                camera,
                min,
                max,
                game_time: 0.0,
                frame_time: dt,
                characters,
                fox: fox_skin,
                physics,
                nav: nav_workload,
                upload_stress,
                last_physics_us: 0.0,
                last_nav_us: 0.0,
                last_upload_stress_us: 0.0,
                core_map: Arc::clone(&core_map),
                main_core_packed: Arc::clone(&main_core_packed),
                worker_core_mask: Arc::clone(&worker_core_mask),
                worker_logical_mask: Arc::clone(&worker_logical_mask),
                worker_smt_hits: Arc::clone(&worker_smt_hits),
                worker_samples: Arc::clone(&worker_samples),
                sampling_active: false,
            }
        };

        // RAII timeline watcher: declared after `player` so it always stops and joins
        // before `player` destroys the Vulkan timeline semaphore, even on panic unwind.
        let watcher = TimelineWatcher::start(
            &player,
            if duration_secs > 0 {
                1_000_000
            } else {
                frames_to_run + 64
            },
        );

        let mut log: Vec<FrameSample> = Vec::with_capacity(frames_to_run);
        let mut live_audio: Option<(Audio, Output)> = None;
        let mut bg_load: Option<BackgroundLoad> = None;

        // Main-thread migration counters (steady state only).
        let mut prev_logical: Option<(u16, u8)> = None;
        let mut prev_core: Option<u8> = None;
        let mut logical_switches = 0usize;
        let mut core_migrations = 0usize;
        let mut main_logical_mask = 0u64;
        let mut main_core_mask = 0u64;
        let mut steady_threads_mid = 0usize;

        let mut drawn = 0usize;
        let mut previous_start: Option<Instant> = None;
        let mut last_drawn = Instant::now();
        let mut steady_start: Option<Instant> = None;
        let mut next_checkpoint_secs = 60u64;
        let mut checkpoint_from = WARMUP;
        const STALLED: Duration = Duration::from_secs(15);

        while !player.closing()
            && if duration_secs > 0 {
                steady_start.is_none_or(|s| s.elapsed().as_secs() < duration_secs)
            } else {
                drawn < frames_to_run
            }
        {
            if drawn == WARMUP {
                steady_start = Some(Instant::now());
                // Start fresh live audio + background load right at steady-state entry so
                // audio histograms cover 100% only the measured window; reset `previous_start`
                // so the one-time WASAPI device open (~20 ms) is not counted as a frame hitch.
                if with_audio {
                    live_audio = Some(start_game_audio(8));
                }
                if scenario == Scenario::MixedBg {
                    let bg_workers = if bg_workers_arg > 0 {
                        bg_workers_arg
                    } else {
                        (topology.available_for_process().physical_cores(None) / 2).clamp(1, 4)
                    };
                    bg_load = Some(BackgroundLoad::start(
                        Arc::clone(&core_map),
                        Arc::clone(&main_core_packed),
                        bg_workers,
                    ));
                }
                previous_start = None;
                game.sampling_active = true;
                STEADY_ALLOCS.store(0, Ordering::Relaxed);
                STEADY_BYTES.store(0, Ordering::Relaxed);
                ALLOC_COUNTING.store(true, Ordering::Relaxed);
            }
            if duration_secs == 0 && drawn == WARMUP + (frames_to_run.saturating_sub(WARMUP)) / 2 {
                steady_threads_mid = count_process_threads();
            }
            if duration_secs > 0
                && let Some(s) = steady_start
                && s.elapsed().as_secs() >= next_checkpoint_secs
            {
                let slice = &log[checkpoint_from.min(log.len())..];
                let cpus: Vec<f64> = slice.iter().map(|f| f.cpu).collect();
                let cp50 = percentile(&cpus, 0.50);
                let cp99 = percentile(&cpus, 0.99);
                let audio_str = live_audio.as_ref().map_or_else(
                    || String::from("n/a"),
                    |(a, o)| {
                        let st = o.stats();
                        format!(
                            "p99={}/max={}us late={} empty={} su={}",
                            st.render.percentile_us(0.99),
                            st.render.max_us(),
                            st.late_wakes,
                            st.empty_wakes,
                            a.stream_underruns()
                        )
                    },
                );
                let q_depth = game.nav.as_ref().map_or(0, |n| n.max_queue_depth);
                println!(
                    "<!-- [soak {:>3}s] frames={drawn} threads={} cpu_p50={cp50:.1}us cpu_p99={cp99:.1}us nav_q={q_depth} audio=({audio_str}) -->",
                    s.elapsed().as_secs(),
                    count_process_threads(),
                );
                steady_threads_mid = count_process_threads();
                checkpoint_from = log.len();
                next_checkpoint_secs += 60;
            }

            let (g0, l0) = current_processor();
            let (c0, _) = core_map.core_of(g0, l0);
            main_core_packed.store((u32::from(l0) << 8) | u32::from(c0), Ordering::Relaxed);
            if drawn >= WARMUP {
                if l0 < 64 {
                    main_logical_mask |= 1u64 << l0;
                }
                if c0 < 64 {
                    main_core_mask |= 1u64 << c0;
                }
                if let Some(pl) = prev_logical
                    && pl != (g0, l0)
                {
                    logical_switches += 1;
                }
                if let Some(pc) = prev_core
                    && pc != c0
                {
                    core_migrations += 1;
                }
                prev_logical = Some((g0, l0));
                prev_core = Some(c0);
            }

            game.last_physics_us = 0.0;
            game.last_nav_us = 0.0;
            game.last_upload_stress_us = 0.0;
            let frame_start = Instant::now();
            let Some(report) = player.frame(&mut game).unwrap_or_else(|e| panic!("{e}")) else {
                if last_drawn.elapsed() > STALLED {
                    println!("mt_bench: stalled after {drawn} frames");
                    std::process::exit(2);
                }
                continue;
            };
            last_drawn = Instant::now();

            if let Some(p) = previous_start
                && let Some(last) = log.last_mut()
            {
                last.interval = (frame_start - p).as_secs_f64() * 1e6;
            }
            previous_start = Some(frame_start);

            let gpu = f64::from(player.graph().gpu_frame_time().unwrap_or(0.0));
            log.push(FrameSample {
                sleep: report.latency_wait,
                wait: report.wait,
                acquire: report.acquire,
                simulate: report.simulate,
                physics: game.last_physics_us,
                nav: game.last_nav_us,
                upload_stress: game.last_upload_stress_us,
                propagate: report.propagate,
                extract: report.extract,
                interpolate: report.interpolate,
                animate: report.animate,
                streaming: report.streaming,
                pools: report.pools,
                upload: report.upload,
                compose: report.compose,
                execute: report.execute,
                submit: report.submit,
                present: report.present,
                cpu: report.cpu,
                interval: 0.0,
                gpu,
                number: report.number,
                input: Some(
                    frame_start
                        + Duration::from_secs_f64(
                            (report.latency_wait + report.wait + report.acquire) * 1e-6,
                        ),
                ),
            });
            drawn += 1;
        }

        ALLOC_COUNTING.store(false, Ordering::Relaxed);
        let steady_allocs = STEADY_ALLOCS.load(Ordering::Relaxed);
        let steady_bytes = STEADY_BYTES.load(Ordering::Relaxed);
        if steady_threads_mid == 0 {
            steady_threads_mid = count_process_threads();
        }

        // Snapshot loaded audio & stop background load before tearing down.
        let loaded_audio = live_audio.take().map(|(audio, mut output)| {
            let info = output.info().clone();
            let stats = output.stats();
            let su = audio.stream_underruns();
            drop(output);
            drop(audio);
            (info, stats, su)
        });
        let bg_stats = bg_load.take().map(|mut bg| {
            bg.stop_and_join();
            (
                bg.workers,
                bg.bg_core_mask.load(Ordering::Relaxed),
                bg.bg_smt_hits.load(Ordering::Relaxed),
                bg.bg_samples.load(Ordering::Relaxed),
                bg.bg_batches.load(Ordering::Relaxed),
            )
        });

        let done_map = watcher.finish();

        // Determinism hash across final mover transforms + physics bodies + nav corners.
        let mut det = StableHasher::new();
        game.spins.for_each(player.world_mut(), |(t, _)| {
            for v in [t.rotation.x, t.rotation.y, t.rotation.z, t.rotation.w] {
                det.write_u64(u64::from(v.to_bits()));
            }
        });
        if let Some(p) = &game.physics {
            p.hash_into(&mut det);
        }
        if let Some(n) = &game.nav {
            det.write_u64(n.completed);
            det.write_u64(n.last_corner_hash);
        }
        let det_hash = det.finish();

        // Measured frames slice (skip WARMUP and drop final frame whose interval is 0).
        let timed: &[FrameSample] = if log.len() > WARMUP + 1 {
            &log[WARMUP..log.len() - 1]
        } else {
            &[]
        };
        let input_lat: Vec<f64> = timed
            .iter()
            .filter_map(|s| {
                let at = done_map.get(&s.number)?.checked_duration_since(s.input?)?;
                Some(at.as_secs_f64() * 1e6)
            })
            .collect();

        let upload_note = if upload_stress_mode != UploadStressMode::None {
            format!(
                " | upload stress: `{}` ({upload_mib} MiB/frame, {upload_chunk_kib} KiB chunks)",
                upload_stress_mode.name()
            )
        } else {
            String::new()
        };
        println!(
            "Adapter: **{adapter_name}** | {}×{} windowed | {} frames ({WARMUP} warm-up, {} measured) | OS threads in steady state: **{}**{upload_note}\n",
            extent.width,
            extent.height,
            drawn,
            timed.len(),
            steady_threads_mid,
        );

        type Col = (&'static str, fn(&FrameSample) -> f64);
        let cols: [Col; 22] = [
            ("latency sleep", |s| s.sleep),
            ("wait for frame slot", |s| s.wait),
            ("acquire", |s| s.acquire),
            ("simulate (total tick)", |s| s.simulate),
            ("  of which Jolt physics step", |s| s.physics),
            ("nav queries (sync in-frame)", |s| s.nav),
            ("upload stress (in-frame copy)", |s| s.upload_stress),
            ("transform propagation", |s| s.propagate),
            ("extraction", |s| s.extract),
            ("interpolation", |s| s.interpolate),
            ("animation (jobs) + poses", |s| s.animate),
            ("streaming update + budget", |s| s.streaming),
            ("pools", |s| s.pools),
            ("scene upload (CPU)", |s| s.upload),
            ("frame renderer compose", |s| s.compose),
            ("graph compile + record", |s| s.execute),
            ("submit", |s| s.submit),
            ("present", |s| s.present),
            ("**CPU frame excl. upload stress**", |s| {
                (s.cpu - s.upload_stress).max(0.0)
            }),
            ("**CPU frame (excl. wait)**", |s| s.cpu),
            ("**Frame interval**", |s| s.interval),
            ("**GPU frame**", |s| s.gpu),
        ];
        println!("### Frame & Stage Timings (µs)\n");
        println!("| Stage | p50 | p95 | p99 | max |\n|---|---:|---:|---:|---:|");
        for (name, f) in cols {
            let v: Vec<f64> = timed.iter().map(f).collect();
            let p50 = percentile(&v, 0.50);
            let p95 = percentile(&v, 0.95);
            let p99 = percentile(&v, 0.99);
            let max = percentile(&v, 1.00);
            if max > 0.0 || name.starts_with("**") {
                println!("| {name} | {p50:.1} | {p95:.1} | {p99:.1} | {max:.1} |");
            }
        }
        if !input_lat.is_empty() {
            println!(
                "| **Input → GPU done** | {:.1} | {:.1} | {:.1} | {:.1} |",
                percentile(&input_lat, 0.50),
                percentile(&input_lat, 0.95),
                percentile(&input_lat, 0.99),
                percentile(&input_lat, 1.00),
            );
        }
        let intervals: Vec<f64> = timed.iter().map(|s| s.interval).collect();
        let med_int = percentile(&intervals, 0.50);
        let hitches = intervals.iter().filter(|&&i| i > 2.0 * med_int).count();
        println!(
            "\nHitches (> 2× median interval {med_int:.0} µs): **{hitches}** / {} frames\n",
            timed.len()
        );

        if let Some(bursts) = &nav_bursts {
            println!("### Navigation Query Scaling (Sponza NavMesh, synchronous single-thread)\n");
            println!(
                "| Batch size (reps) | p50 total µs | p99 total µs | p50 µs/query | Queue depth |"
            );
            println!("|---|---:|---:|---:|---:|");
            for &(batch, reps, p50, p99) in bursts {
                println!(
                    "| {batch} (n={reps}) | {p50:.1} | {p99:.1} | {:.2} | 0 (sync) |",
                    p50 / batch as f64
                );
            }
            if let Some(n) = &game.nav {
                let nav_v: Vec<f64> = timed.iter().map(|s| s.nav).collect();
                let mode_str = match n.mode {
                    NavMode::Sync => "sync",
                    NavMode::Async => "async NavPathQueue",
                };
                println!(
                    "\nIn-frame nav ({mode_str}, {} queries/frame, {} completed, max queue depth {}): p50 {:.1} µs ({:.2} µs/q), p95 {:.1} µs, p99 {:.1} µs, max {:.1} µs.\n",
                    n.queries_per_frame,
                    n.completed,
                    n.max_queue_depth,
                    percentile(&nav_v, 0.50),
                    percentile(&nav_v, 0.50) / n.queries_per_frame.max(1) as f64,
                    percentile(&nav_v, 0.95),
                    percentile(&nav_v, 0.99),
                    percentile(&nav_v, 1.00),
                );
            }
        }

        if idle_audio.is_some() || loaded_audio.is_some() {
            println!(
                "### WASAPI Audio Stability (128 voices, 9 buses, 26 DSP effects, 8 streams)\n"
            );
            if let Some((info, _, _)) = loaded_audio.as_ref().or(idle_audio.as_ref()) {
                let period_us = info.period_frames as f64 / info.sample_rate as f64 * 1e6;
                println!(
                    "Device: `{}` | mode: `{:?}` | {} Hz | period: {} frames (**{:.2} ms**) | buffer: {} frames | queue: {} frames\n",
                    info.device,
                    info.mode,
                    info.sample_rate,
                    info.period_frames,
                    period_us / 1e3,
                    info.buffer_frames,
                    info.queue_frames,
                );
                println!(
                    "| Phase | Callbacks | Render p50/p95/p99/max µs (p99% / max% period) | Interval p50/p95/p99/max µs | Late wakes (>1.5×) | Empty wakes (underruns) | Stream underruns |"
                );
                println!("|---|---:|---|---|---:|---:|---:|");
                if let Some((ii, istats, isu)) = &idle_audio {
                    let ip = ii.period_frames as f64 / ii.sample_rate as f64 * 1e6;
                    print_audio_row("Idle CPU ref", ip, istats, *isu);
                }
                if let Some((li, lstats, lsu)) = &loaded_audio {
                    let lp = li.period_frames as f64 / li.sample_rate as f64 * 1e6;
                    print_audio_row("Under full load", lp, lstats, *lsu);
                }
                println!();
            }
        }

        let n_frames = timed.len().max(1);
        let w_samples = worker_samples.load(Ordering::Relaxed);
        let w_smt = worker_smt_hits.load(Ordering::Relaxed);
        let w_cores = worker_core_mask.load(Ordering::Relaxed).count_ones();
        let w_logicals = worker_logical_mask.load(Ordering::Relaxed).count_ones();
        println!(
            "### Thread Migrations, Approximate SMT Overlap Proxy, Allocations & Determinism\n"
        );
        println!(
            "- **Main thread:** logical CPU switches = **{logical_switches}** ({:.1}% frames), physical core migrations = **{core_migrations}** ({:.1}% frames), distinct logical CPUs = {}, distinct physical cores = {}.",
            logical_switches as f64 / n_frames as f64 * 100.0,
            core_migrations as f64 / n_frames as f64 * 100.0,
            main_logical_mask.count_ones(),
            main_core_mask.count_ones(),
        );
        if w_samples > 0 {
            println!(
                "- **Job workers (`Player::jobs`, animation):** {w_samples} samples across {w_logicals} logical CPUs / {w_cores} physical cores; last-sampled main-core SMT sibling overlap (proxy, not simultaneous co-execution) = **{w_smt}** ({:.2}%).",
                w_smt as f64 / w_samples as f64 * 100.0,
            );
        }
        if let Some((bworkers, bmask, bsmt, bsamples, bbatches)) = bg_stats {
            println!(
                "- **Background load (`BelowNormal`/`Lowest`, {bworkers} workers):** {bbatches} batches ({bsamples} chunk samples) across {} physical cores; last-sampled main-core SMT sibling overlap (proxy, not simultaneous co-execution) = **{bsmt}** ({:.2}%).",
                bmask.count_ones(),
                bsmt as f64 / bsamples.max(1) as f64 * 100.0,
            );
        }
        println!(
            "- **Steady-state Rust allocations ({} frames):** **{steady_allocs}** allocs ({:.2}/frame, {:.1} KiB total).",
            n_frames,
            steady_allocs as f64 / n_frames as f64,
            steady_bytes as f64 / 1024.0,
        );
        println!("- **Determinism hash:** `0x{det_hash:016x}`\n");

        if let Some(stress) = game.upload_stress.take() {
            let _ = player.device().wait_idle();
            let setup = player.setup();
            stress.destroy(&mut *setup.allocator);
        }
        drop(player);
    }
}
