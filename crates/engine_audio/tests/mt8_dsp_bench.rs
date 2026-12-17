//! MT-8 audio measurement: sequential mixer & DSP under typical, heavy, and extreme loads
//! versus parallel independent bus DSP (shared job pool vs dedicated RT helpers, quiet and
//! under CPU contention), plus concurrent stream decoding headroom.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_audio::dsp::{Biquad, Block, Compressor, Delay, Effect, FilterKind, Limiter, Reverb};
use engine_audio::{Audio, AudioConfig, BusId, Clip, DecodeError, Decoder, PlayParams};
use engine_core::jobs::ThreadPool;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

fn stats(mut samples: Vec<f64>) -> (f64, f64, f64, f64) {
    samples.sort_by(|a, b| a.total_cmp(b));
    let n = samples.len();
    let pct = |p: f64| samples[((n - 1) as f64 * p).round() as usize];
    (pct(0.50), pct(0.95), pct(0.99), samples[n - 1])
}

fn make_sine_clip(sample_rate: u32, seconds: f32) -> Clip {
    let frames = (sample_rate as f32 * seconds) as usize;
    let mut samples = Vec::with_capacity(frames * 2);
    for i in 0..frames {
        let t = i as f32 / sample_rate as f32;
        let l = (t * 440.0 * core::f32::consts::TAU).sin() * 0.25;
        let r = (t * 554.37 * core::f32::consts::TAU).sin() * 0.25;
        samples.push(l);
        samples.push(r);
    }
    Clip::from_interleaved(sample_rate, 2, &samples).unwrap()
}

fn bench_full_mixer(
    label: &str,
    leaf_buses: usize,
    voices: usize,
    sample_rate: u32,
    block_frames: usize,
    warmup: usize,
    runs: usize,
) {
    let (mut audio, mut renderer) = Audio::new(&AudioConfig {
        max_voices: voices as u32,
        max_real_voices: voices as u32,
        max_buses: (leaf_buses + 2) as u32,
        max_effects: (leaf_buses * 4 + 4) as u32,
        command_capacity: 2048,
        ..AudioConfig::default()
    });
    let mut buses = Vec::with_capacity(leaf_buses);
    for i in 0..leaf_buses {
        let b = audio.add_bus(&format!("leaf-{i}"), BusId::MASTER).unwrap();
        audio
            .add_effect(b, Biquad::new(FilterKind::Peak, 1200.0, 1.0, 3.0))
            .unwrap();
        audio.add_effect(b, Compressor::new(-18.0, 4.0)).unwrap();
        audio.add_effect(b, Delay::new(0.12, 0.35, 0.25)).unwrap();
        audio.add_effect(b, Reverb::new(1.5, 0.7)).unwrap();
        buses.push(b);
    }
    audio.add_effect(BusId::MASTER, Limiter::new(-1.0)).unwrap();

    let clip = make_sine_clip(sample_rate, 2.0);
    for i in 0..voices {
        let bus = buses[i % leaf_buses];
        let _ = audio.play_with(
            &clip,
            &PlayParams {
                bus,
                gain: 0.15,
                looping: true,
                ..PlayParams::default()
            },
        );
    }
    let mut out = vec![0.0f32; block_frames * 2];
    let mut samples = Vec::with_capacity(runs);
    for r in 0..(warmup + runs) {
        let t = Instant::now();
        renderer.render(&mut out, 2);
        if r >= warmup {
            samples.push(t.elapsed().as_secs_f64() * 1e6);
        }
    }
    let (p50, p95, p99, max) = stats(samples);
    let period_us = block_frames as f64 / sample_rate as f64 * 1e6;
    println!(
        "{label:<28} | block={block_frames:>3} ({period_us:>5.0} µs) | p50={p50:>7.1} p95={p95:>7.1} p99={p99:>7.1} max={max:>7.1} µs | p99={:>5.2}% max={:>5.2}%",
        p99 / period_us * 100.0,
        max / period_us * 100.0,
    );
}

struct BusChain {
    left: Vec<f32>,
    right: Vec<f32>,
    fx: [Box<dyn Effect>; 4],
}

impl BusChain {
    fn new(sample_rate: u32, block_frames: usize, seed: usize) -> Self {
        let mut left = vec![0.0f32; block_frames];
        let mut right = vec![0.0f32; block_frames];
        for i in 0..block_frames {
            let t = (i + seed * 13) as f32 / sample_rate as f32;
            left[i] = (t * 440.0 * core::f32::consts::TAU).sin() * 0.2;
            right[i] = (t * 660.0 * core::f32::consts::TAU).sin() * 0.2;
        }
        let mut fx: [Box<dyn Effect>; 4] = [
            Box::new(Biquad::new(FilterKind::Peak, 1200.0, 1.0, 3.0)),
            Box::new(Compressor::new(-18.0, 4.0)),
            Box::new(Delay::new(0.12, 0.35, 0.25)),
            Box::new(Reverb::new(1.5, 0.7)),
        ];
        for e in &mut fx {
            e.prepare(sample_rate);
        }
        Self { left, right, fx }
    }

    fn process(&mut self) {
        for e in &mut self.fx {
            e.process(Block {
                left: &mut self.left,
                right: &mut self.right,
                sidechain: None,
            });
        }
    }
}

/// Synthetic compressed-like decoder (~60 ns/frame decode cost, comparable to Vorbis/Opus).
struct SyntheticDecoder {
    sample_rate: u32,
    channels: u16,
    phase: f32,
    cost_iters: usize,
}

impl Decoder for SyntheticDecoder {
    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
    fn channels(&self) -> u16 {
        self.channels
    }
    fn frames(&self) -> Option<u64> {
        Some(u64::from(self.sample_rate) * 60)
    }
    fn read(&mut self, out: &mut [f32]) -> Result<usize, DecodeError> {
        let ch = usize::from(self.channels);
        let frames = out.len() / ch;
        let mut acc = self.phase;
        for f in 0..frames {
            let mut v = acc;
            for _ in 0..self.cost_iters {
                v = v.sin() * 0.5 + 0.1;
            }
            acc += 0.01;
            for c in 0..ch {
                out[f * ch + c] = v * 0.1;
            }
        }
        self.phase = acc;
        Ok(frames)
    }
    fn seek(&mut self, _frame: u64) -> Result<(), DecodeError> {
        self.phase = 0.0;
        Ok(())
    }
}

#[test]
#[ignore = "a measurement"]
fn measure_mt8_audio_dsp_and_streams() {
    let sample_rate = 48_000u32;
    let warmup = 60usize;
    let runs = 300usize;

    println!("=== MT-8 Part 1: Full Sequential Audio::render (48 kHz) ===");
    for &block in &[128usize, 256, 480] {
        bench_full_mixer(
            "Typical (9 buses, 37 FX)",
            9,
            128,
            sample_rate,
            block,
            warmup,
            runs,
        );
        bench_full_mixer(
            "Heavy (16 buses, 65 FX)",
            16,
            128,
            sample_rate,
            block,
            warmup,
            runs,
        );
        bench_full_mixer(
            "Extreme (32 buses, 129 FX)",
            32,
            128,
            sample_rate,
            block,
            warmup,
            runs,
        );
    }

    println!(
        "\n=== MT-8 Part 2: Independent Leaf-Bus DSP (Sequential vs Shared Pool vs Dedicated Pool) ==="
    );
    let shared_jobs = Arc::new(ThreadPool::builder().workers(7).build().unwrap());
    let dedicated_rt = Arc::new(ThreadPool::builder().workers(3).build().unwrap());

    for &(buses_n, block) in &[(16usize, 480usize), (32, 480), (32, 128)] {
        let period_us = block as f64 / sample_rate as f64 * 1e6;
        let mut chains: Vec<BusChain> = (0..buses_n)
            .map(|i| BusChain::new(sample_rate, block, i))
            .collect();

        // 1. Sequential
        let mut seq_s = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            for c in &mut chains {
                c.process();
            }
            if r >= warmup {
                seq_s.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let (sp50, sp95, sp99, smax) = stats(seq_s);

        // 2. Shared pool (quiet)
        let mut sh_q = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            shared_jobs.scope(|s| {
                for chunk in chains.chunks_mut(4) {
                    s.spawn(move || {
                        for c in chunk {
                            c.process();
                        }
                    });
                }
            });
            if r >= warmup {
                sh_q.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let (qp50, qp95, qp99, qmax) = stats(sh_q);

        // 3. Shared pool (UNDER CONTENTION: continuous 1.5 ms frame bursts on the SAME shared pool)
        let stop_load = Arc::new(AtomicBool::new(false));
        let load_flag = Arc::clone(&stop_load);
        let load_pool = Arc::clone(&shared_jobs);
        let hog = std::thread::spawn(move || {
            let mut acc = 0u64;
            while !load_flag.load(Ordering::Relaxed) {
                load_pool.scope(|s| {
                    for k in 0..7u64 {
                        s.spawn(move || {
                            let start = Instant::now();
                            let mut x = k.wrapping_add(1);
                            while start.elapsed() < Duration::from_micros(1500) {
                                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                            }
                            std::hint::black_box(x);
                        });
                    }
                });
                acc = acc.wrapping_add(1);
            }
            std::hint::black_box(acc);
        });
        let mut sh_busy = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            shared_jobs.scope(|s| {
                for chunk in chains.chunks_mut(4) {
                    s.spawn(move || {
                        for c in chunk {
                            c.process();
                        }
                    });
                }
            });
            if r >= warmup {
                sh_busy.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        stop_load.store(true, Ordering::Relaxed);
        hog.join().unwrap();
        let (bp50, bp95, bp99, bmax) = stats(sh_busy);

        // 4. Dedicated 3-worker audio pool (quiet, then under 8-thread background CPU load)
        let mut ded_q = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            dedicated_rt.scope(|s| {
                for chunk in chains.chunks_mut(4) {
                    s.spawn(move || {
                        for c in chunk {
                            c.process();
                        }
                    });
                }
            });
            if r >= warmup {
                ded_q.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let (dp50, dp95, dp99, dmax) = stats(ded_q);

        let stop_bg = Arc::new(AtomicBool::new(false));
        let bg_sink = Arc::new(AtomicU64::new(0));
        let mut bg_threads = Vec::new();
        for tid in 0..8u64 {
            let f = Arc::clone(&stop_bg);
            let s = Arc::clone(&bg_sink);
            bg_threads.push(std::thread::spawn(move || {
                let mut x = tid + 1;
                while !f.load(Ordering::Relaxed) {
                    for _ in 0..10_000 {
                        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    }
                }
                s.fetch_add(x, Ordering::Relaxed);
            }));
        }
        let mut ded_bg = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            dedicated_rt.scope(|s| {
                for chunk in chains.chunks_mut(4) {
                    s.spawn(move || {
                        for c in chunk {
                            c.process();
                        }
                    });
                }
            });
            if r >= warmup {
                ded_bg.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        let mut seq_bg = Vec::with_capacity(runs);
        for r in 0..(warmup + runs) {
            let t = Instant::now();
            for c in &mut chains {
                c.process();
            }
            if r >= warmup {
                seq_bg.push(t.elapsed().as_secs_f64() * 1e6);
            }
        }
        stop_bg.store(true, Ordering::Relaxed);
        for th in bg_threads {
            th.join().unwrap();
        }
        let (dbg50, dbg95, dbg99, dbgmax) = stats(ded_bg);
        let (sbg50, sbg95, sbg99, sbgmax) = stats(seq_bg);

        println!(
            "\nLeaf buses = {buses_n} ({} FX), block = {block} ({period_us:.0} µs):",
            buses_n * 4
        );
        println!(
            "  Sequential (quiet)        : p50={sp50:>7.1} p95={sp95:>7.1} p99={sp99:>7.1} max={smax:>7.1} µs"
        );
        println!(
            "  Sequential (8T bg load)   : p50={sbg50:>7.1} p95={sbg95:>7.1} p99={sbg99:>7.1} max={sbgmax:>7.1} µs"
        );
        println!(
            "  Shared pool (quiet)       : p50={qp50:>7.1} p95={qp95:>7.1} p99={qp99:>7.1} max={qmax:>7.1} µs ({:.2}x)",
            sp50 / qp50
        );
        println!(
            "  Shared pool (CONTENDED!)  : p50={bp50:>7.1} p95={bp95:>7.1} p99={bp99:>7.1} max={bmax:>7.1} µs ({:.2}x)",
            sp50 / bp50
        );
        println!(
            "  Dedicated 3w (quiet)      : p50={dp50:>7.1} p95={dp95:>7.1} p99={dp99:>7.1} max={dmax:>7.1} µs ({:.2}x)",
            sp50 / dp50
        );
        println!(
            "  Dedicated 3w (8T bg load) : p50={dbg50:>7.1} p95={dbg95:>7.1} p99={dbg99:>7.1} max={dbgmax:>7.1} µs ({:.2}x)",
            sbg50 / dbg50
        );
    }

    println!(
        "\n=== MT-8 Part 3: Concurrent StreamThread Decoding (48 kHz, 200 ms ring, 10 ms render steps) ==="
    );
    let timer = engine_platform::time::HighResTimer::new().unwrap();
    for &streams in &[8usize, 16, 32] {
        let (mut audio, mut renderer) = Audio::new(&AudioConfig {
            max_voices: 128,
            max_real_voices: 128,
            stream_buffer_ms: 200,
            ..AudioConfig::default()
        });
        for _ in 0..streams {
            let dec = Box::new(SyntheticDecoder {
                sample_rate,
                channels: 2,
                phase: 0.0,
                cost_iters: 4,
            });
            let _ = audio.play_stream(
                dec,
                &PlayParams {
                    looping: true,
                    gain: 0.05,
                    ..PlayParams::default()
                },
            );
        }
        let mut out = vec![0.0f32; 480 * 2];
        let mut render_us = Vec::with_capacity(100);
        for _ in 0..100 {
            let t = Instant::now();
            renderer.render(&mut out, 2);
            render_us.push(t.elapsed().as_secs_f64() * 1e6);
            timer.sleep(Duration::from_millis(5)).unwrap();
        }
        let (p50, _, p99, max) = stats(render_us);
        println!(
            "  streams={streams:>2} | audio.render p50={p50:>5.1} p99={p99:>5.1} max={max:>5.1} µs | stream_underruns={} | stream_errors={}",
            audio.stream_underruns(),
            audio.stream_errors(),
        );
    }
}
