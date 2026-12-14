//! 2D lighting benchmark and image-quality comparison (ADR 0125, E13-6).
//!
//! Compares `LightPath2d::Direct`, `LightPath2d::Texture` (half-resolution irradiance)
//! and unlit rendering across 1920×1080 and 640×360 in `R16G16B16A16_SFLOAT` for 8 and
//! 64 small and large shadowed lights with shared sprite overdraw and polygon occluders.
//! Reports per-pass GPU medians (`2d shadows`, `2d light texture`, `2d`, total), CPU
//! preparation medians, and Direct-vs-Texture pixel error metrics.
//!
//! `cargo run -p engine_render2d --release --example light_bench`

#![allow(missing_docs, clippy::print_stdout, clippy::unwrap_used)]

use engine_core::math::{Vec2, Vec3, Vec4};
use engine_render::graph::{Access, BufferState, ImportedBuffer, RenderGraph, TextureDesc};
use engine_render::texture::GpuTexture;
use engine_render::upload::UploadRing;
use engine_render2d::{
    Canvas, Light2d, LightPath2d, LightShape2d, Lighting2d, Order, Quad, QuadMode, Renderer2d,
    Shadow2d, View2d,
};
use engine_rhi::ash::vk;
use engine_rhi::{
    AdapterPreference, Allocator, Bindless, Device, Instance, InstanceDesc, MemoryLocation,
};
use std::time::Instant;

const WARMUP: usize = 10;
const FRAMES: usize = 40;
const FOREGROUND_SPRITES: usize = 900;
const OCCLUDER_PILLARS: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SurfaceMode {
    Flat,
    NormalFg,
}

impl SurfaceMode {
    fn label(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::NormalFg => "normal-fg",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LightCase {
    Unlit,
    Small8,
    Small64,
    Large8,
    Large64,
}

impl LightCase {
    fn label(self) -> &'static str {
        match self {
            Self::Unlit => "unlit",
            Self::Small8 => "8 small",
            Self::Small64 => "64 small",
            Self::Large8 => "8 large",
            Self::Large64 => "64 large",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BenchMode {
    Unlit,
    Direct,
    Texture,
}

impl BenchMode {
    fn label(self) -> &'static str {
        match self {
            Self::Unlit => "Unlit",
            Self::Direct => "Direct",
            Self::Texture => "Texture",
        }
    }
}

fn median(values: &mut [f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

/// Decodes IEEE-754 binary16 bits into `f32`.
fn f16_to_f32(bits: u16) -> f32 {
    let sign = u32::from(bits >> 15) << 31;
    let exp = u32::from((bits >> 10) & 0x1f);
    let mant = u32::from(bits & 0x3ff);
    let out = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut m = mant;
            let mut e = 127 - 14;
            while (m & 0x400) == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (e << 23) | ((m & 0x3ff) << 13)
        }
    } else if exp == 31 {
        sign | (0xff << 23) | (mant << 13)
    } else {
        sign | ((exp + (127 - 15)) << 23) | (mant << 13)
    };
    f32::from_bits(out)
}

fn linear_to_srgb_255(v: f32) -> f32 {
    let x = v.clamp(0.0, 1.0);
    let s = if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    };
    s * 255.0
}

/// Builds a deterministic scene: a full-screen background plus 900 overlapping sprites
/// (48×48 at 1080p, scaled proportionally at 640×360).
fn build_canvas(
    canvas: &mut Canvas,
    width: u32,
    height: u32,
    albedos: &[u32],
    normal_tex: u32,
    surface: SurfaceMode,
) {
    canvas.clear();
    let (w, h) = (width as f32, height as f32);
    // Full-screen background sprite (1x coverage).
    canvas.draw(
        &Quad::sprite(albedos[0], Vec2::new(w * 0.5, h * 0.5), Vec2::new(w, h))
            .color(Vec4::new(0.75, 0.78, 0.82, 1.0))
            .order(Order::layer(-1)),
    );
    // 900 overlapping foreground sprites (~1.0x additional coverage, ~2x total overdraw).
    let sprite_size = (h * (48.0 / 1080.0)).max(8.0);
    for i in 0..FOREGROUND_SPRITES {
        let fx = ((i as f32 * 0.618_034 + 0.13).fract()) * w;
        let fy = ((i as f32 * 0.414_214 + 0.27).fract()) * h;
        let quad = Quad::sprite(
            albedos[1 + (i % (albedos.len() - 1))],
            Vec2::new(fx, fy),
            Vec2::splat(sprite_size),
        )
        .order(Order::y_sorted(0, fy));
        match surface {
            SurfaceMode::Flat => canvas.draw(&quad),
            SurfaceMode::NormalFg => canvas.draw_with_normal(&quad, normal_tex),
        }
    }
    canvas.prepare();
}

/// Populates identical occluders (16 pillars = 64 edges) and lights for `case` and `shadow`.
fn build_lighting(
    lighting: &mut Lighting2d,
    width: u32,
    height: u32,
    case: LightCase,
    path: LightPath2d,
    shadow: Shadow2d,
    frame: usize,
) {
    lighting.clear();
    lighting.path = path;
    if case == LightCase::Unlit {
        return;
    }
    let (w, h) = (width as f32, height as f32);
    lighting.ambient = Some(Vec3::splat(0.06));

    // 16 diamond/box pillars (64 occluder edges) spread across the screen.
    let pillar_r = h * 0.032;
    for i in 0..OCCLUDER_PILLARS {
        let gx = (i % 4) as f32 + 0.5;
        let gy = (i / 4) as f32 + 0.5;
        let cx = (gx / 4.0 + ((i as f32 * 0.37).sin()) * 0.04) * w;
        let cy = (gy / 4.0 + ((i as f32 * 0.53).cos()) * 0.04) * h;
        lighting.polygon(&[
            Vec2::new(cx - pillar_r, cy - pillar_r * 0.7),
            Vec2::new(cx + pillar_r * 0.8, cy - pillar_r),
            Vec2::new(cx + pillar_r, cy + pillar_r * 0.7),
            Vec2::new(cx - pillar_r * 0.8, cy + pillar_r),
        ]);
    }

    let (count, large) = match case {
        LightCase::Unlit => (0, false),
        LightCase::Small8 => (8, false),
        LightCase::Small64 => (64, false),
        LightCase::Large8 => (8, true),
        LightCase::Large64 => (64, true),
    };
    let radius = if large { w * 0.65 } else { w * 0.14 };
    let energy = if large {
        if count == 64 { 0.08 } else { 0.35 }
    } else if count == 64 {
        0.55
    } else {
        1.1
    };
    let drift = frame as f32 * 0.002;
    for i in 0..count {
        let hue = (i as f32 * 0.618_034).fract();
        let tau = core::f32::consts::TAU;
        let color = Vec3::new(
            0.5 + 0.5 * (hue * tau).cos(),
            0.5 + 0.5 * (hue * tau + tau / 3.0).cos(),
            0.5 + 0.5 * (hue * tau + 2.0 * tau / 3.0).cos(),
        ) * energy;

        // Include one directional light in the large-light cases so all light types are exercised.
        if large && i + 1 == count {
            let mut sun = Light2d::directional(Vec2::new(0.8, 0.6), Vec3::splat(energy * 0.6));
            sun.shadow = shadow;
            lighting.lights.push(sun);
            continue;
        }

        let fx = ((i as f32 * 0.754_878 + 0.17 + drift).fract()) * (w * 0.88) + w * 0.06;
        let fy = ((i as f32 * 0.569_840 + 0.23 - drift * 0.7).fract()) * (h * 0.88) + h * 0.06;
        let center = Vec2::new(fx, fy);
        let is_spot = i % 4 == 3;
        let shape = if is_spot {
            let angle = i as f32 * 1.1 + drift;
            LightShape2d::Spot {
                center,
                radius,
                direction: Vec2::new(angle.cos(), angle.sin()),
                inner: 0.45,
                outer: 0.85,
            }
        } else {
            LightShape2d::Point { center, radius }
        };
        lighting.lights.push(Light2d {
            shape,
            color,
            height: 0.35 * radius,
            shadow,
        });
    }
}

struct QualityMetrics {
    mae_srgb: f64,
    rmse_srgb: f64,
    p99_srgb: f64,
    max_srgb: f64,
    pct_gt2: f64,
    pct_gt10: f64,
}

fn compare_hdr_f16(direct_bytes: &[u8], texture_bytes: &[u8]) -> QualityMetrics {
    let pixel_count = direct_bytes.len() / 8;
    let mut diffs = Vec::with_capacity(pixel_count);
    let mut sum_abs = 0.0f64;
    let mut sum_sq = 0.0f64;
    let mut max_d = 0.0f64;
    let mut gt2 = 0usize;
    let mut gt10 = 0usize;

    for p in 0..pixel_count {
        let base = p * 8;
        let mut px_max = 0.0f64;
        for c in 0..3 {
            let off = base + c * 2;
            let a = linear_to_srgb_255(f16_to_f32(u16::from_le_bytes([
                direct_bytes[off],
                direct_bytes[off + 1],
            ])));
            let b = linear_to_srgb_255(f16_to_f32(u16::from_le_bytes([
                texture_bytes[off],
                texture_bytes[off + 1],
            ])));
            let d = f64::from((a - b).abs());
            sum_abs += d;
            sum_sq += d * d;
            if d > px_max {
                px_max = d;
            }
        }
        if px_max > max_d {
            max_d = px_max;
        }
        if px_max > 2.0 {
            gt2 += 1;
        }
        if px_max > 10.0 {
            gt10 += 1;
        }
        diffs.push(px_max);
    }
    diffs.sort_by(f64::total_cmp);
    let p99 = diffs.get((diffs.len() * 99) / 100).copied().unwrap_or(0.0);
    let channels = (pixel_count * 3).max(1) as f64;
    let pixels = pixel_count.max(1) as f64;
    QualityMetrics {
        mae_srgb: sum_abs / channels,
        rmse_srgb: (sum_sq / channels).sqrt(),
        p99_srgb: p99,
        max_srgb: max_d,
        pct_gt2: 100.0 * gt2 as f64 / pixels,
        pct_gt10: 100.0 * gt10 as f64 / pixels,
    }
}

fn main() {
    let instance = Instance::new(&InstanceDesc {
        app_name: String::from("light_bench"),
        validation: false,
        debug_utils: true,
        surface: false,
        headless_surface: false,
        sync_validation: false,
    })
    .unwrap();
    let preference = AdapterPreference::from_env().unwrap_or(AdapterPreference::HighPerformance);
    let adapter = instance.select_adapter(&preference).unwrap();
    let device = Device::new(&instance, &adapter).unwrap();
    let d = device.raw();
    let mut allocator = Allocator::new(&device);
    let bindless = Bindless::new(&device).unwrap();
    let target_format = vk::Format::R16G16B16A16_SFLOAT;
    let tex_format = vk::Format::R8G8B8A8_UNORM;
    let mut ring = UploadRing::new(&device, &mut allocator, 1, 8 << 20).unwrap();
    let mut graph = RenderGraph::new(&device, 1);

    let readback_max = u64::from(1920u32 * 1080 * 8);
    let (readback, readback_mem) = allocator
        .create_buffer(
            &vk::BufferCreateInfo::default()
                .size(readback_max)
                .usage(vk::BufferUsageFlags::TRANSFER_DST),
            MemoryLocation::Readback,
        )
        .unwrap();

    // SAFETY: plain command pool and buffer creation.
    let (pool, cmd) = unsafe {
        let pool = d
            .create_command_pool(
                &vk::CommandPoolCreateInfo::default()
                    .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                    .queue_family_index(device.graphics.family),
                None,
            )
            .unwrap();
        let cmd = d
            .allocate_command_buffers(
                &vk::CommandBufferAllocateInfo::default()
                    .command_pool(pool)
                    .command_buffer_count(1),
            )
            .unwrap()[0];
        (pool, cmd)
    };

    // Four 32×32 albedo sprites and one 32×32 hemisphere normal map (linear RGBA8).
    let mut textures: Vec<GpuTexture> = (0..5)
        .map(|_| GpuTexture::new(&device, &mut allocator, &bindless, tex_format, 32, 32).unwrap())
        .collect();
    let mut pixel_data: Vec<Vec<u8>> = (0..4u8)
        .map(|k| {
            let mut data = Vec::with_capacity(32 * 32 * 4);
            for y in 0..32 {
                for x in 0..32 {
                    let r = Vec2::new(x as f32 - 15.5, y as f32 - 15.5).length() / 16.0;
                    let a = if k == 0 {
                        1.0
                    } else {
                        ((1.0 - r) * 2.5).clamp(0.0, 1.0)
                    };
                    let shade = if k == 0 {
                        200 - ((x ^ y) & 3) as u8 * 8
                    } else {
                        80 + 45 * k
                    };
                    data.extend_from_slice(&[shade, 220 - 30 * k, 150, (a * 255.0) as u8]);
                }
            }
            data
        })
        .collect();
    let mut normal_pixels = Vec::with_capacity(32 * 32 * 4);
    for y in 0..32 {
        for x in 0..32 {
            let nx = (x as f32 - 15.5) / 16.0;
            let ny = (15.5 - y as f32) / 16.0;
            let nz = (1.0 - (nx * nx + ny * ny).min(0.85)).sqrt();
            let n = Vec3::new(nx, ny, nz).normalize();
            normal_pixels.extend_from_slice(&[
                ((n.x * 0.5 + 0.5) * 255.0) as u8,
                ((n.y * 0.5 + 0.5) * 255.0) as u8,
                ((n.z * 0.5 + 0.5) * 255.0) as u8,
                255,
            ]);
        }
    }
    pixel_data.push(normal_pixels);

    let albedos: Vec<u32> = textures[..4]
        .iter()
        .map(GpuTexture::sampled_index)
        .collect();
    let normal_tex = textures[4].sampled_index();

    let mut renderer = Renderer2d::new(
        &device,
        &mut allocator,
        &bindless,
        target_format,
        QuadMode::for_device(&device),
    )
    .unwrap();
    renderer.enable_lighting(&device, &bindless).unwrap();
    device.wait_for_pipeline_warm_up();

    // Upload textures once before timing.
    {
        // SAFETY: one-shot upload, waited on immediately.
        unsafe {
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .unwrap();
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .unwrap();
        }
        ring.begin_slot(0);
        {
            // SAFETY: nothing is in flight.
            let mut fg = unsafe { graph.begin_slot(0, cmd) };
            for (tex, data) in textures.iter().zip(&pixel_data) {
                tex.upload(&mut fg, &mut ring, data).unwrap();
            }
            fg.execute_with_bindless(&mut allocator, Some(&bindless))
                .unwrap();
        }
        // SAFETY: as above.
        unsafe {
            d.end_command_buffer(cmd).unwrap();
            let infos = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
            d.queue_submit2(
                device.graphics.raw,
                &[vk::SubmitInfo2::default().command_buffer_infos(&infos)],
                vk::Fence::null(),
            )
            .unwrap();
            device.wait_idle().unwrap();
        }
    }

    println!(
        "### 2D lighting benchmark (R16G16B16A16_SFLOAT, {FOREGROUND_SPRITES} overlapping sprites + background, {OCCLUDER_PILLARS} pillars / {} edges, Filtered shadows)\n",
        OCCLUDER_PILLARS * 4
    );
    println!("Device: {}\n", device.adapter().summary());
    println!(
        "| resolution | surface | lights | path | CPU prep µs | GPU shadows µs | GPU light tex µs | GPU 2d µs | GPU total µs |"
    );
    println!("|---|---|---|---|---:|---:|---:|---:|---:|");

    let mut canvas = Canvas::new();
    let mut lighting = Lighting2d::default();

    for &(width, height) in &[(1920u32, 1080u32), (640u32, 360u32)] {
        let view = View2d::pixels(width, height);
        for surface in [SurfaceMode::Flat, SurfaceMode::NormalFg] {
            build_canvas(&mut canvas, width, height, &albedos, normal_tex, surface);
            let cases = [
                LightCase::Unlit,
                LightCase::Small8,
                LightCase::Small64,
                LightCase::Large8,
                LightCase::Large64,
            ];
            for case in cases {
                let modes: &[BenchMode] = if case == LightCase::Unlit {
                    &[BenchMode::Unlit]
                } else {
                    &[BenchMode::Direct, BenchMode::Texture]
                };
                for &mode in modes {
                    let path = if mode == BenchMode::Texture {
                        LightPath2d::Texture
                    } else {
                        LightPath2d::Direct
                    };
                    let (mut cpu_prep, mut gpu_shadow, mut gpu_tex, mut gpu_draw, mut gpu_total) =
                        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());

                    for frame in 0..WARMUP + FRAMES {
                        // SAFETY: previous frame completed.
                        unsafe {
                            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                                .unwrap();
                            d.begin_command_buffer(
                                cmd,
                                &vk::CommandBufferBeginInfo::default()
                                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                            )
                            .unwrap();
                        }
                        ring.begin_slot(0);
                        let prep_start = Instant::now();
                        build_lighting(
                            &mut lighting,
                            width,
                            height,
                            case,
                            path,
                            Shadow2d::Filtered,
                            frame,
                        );
                        {
                            // SAFETY: nothing is in flight.
                            let mut fg = unsafe { graph.begin_slot(0, cmd) };
                            let target = fg.create_texture(
                                "target",
                                TextureDesc::new_2d(target_format, width, height),
                            );
                            if mode == BenchMode::Unlit {
                                renderer
                                    .add_pass(
                                        &mut fg,
                                        &mut ring,
                                        &bindless,
                                        &canvas,
                                        &view,
                                        target,
                                        Some([0.0, 0.0, 0.0, 1.0]),
                                    )
                                    .unwrap();
                            } else {
                                renderer
                                    .add_lit_pass(
                                        &mut fg,
                                        &mut ring,
                                        &bindless,
                                        &canvas,
                                        &view,
                                        target,
                                        Some([0.0, 0.0, 0.0, 1.0]),
                                        &mut lighting,
                                    )
                                    .unwrap();
                            }
                            fg.add_pass("consume")
                                .read(target, Access::TransferRead)
                                .side_effects()
                                .execute(|_| {});
                            fg.execute_with_bindless(&mut allocator, Some(&bindless))
                                .unwrap();
                        }
                        let prep_elapsed = prep_start.elapsed();
                        // SAFETY: as above.
                        unsafe {
                            d.end_command_buffer(cmd).unwrap();
                            let infos =
                                [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
                            d.queue_submit2(
                                device.graphics.raw,
                                &[vk::SubmitInfo2::default().command_buffer_infos(&infos)],
                                vk::Fence::null(),
                            )
                            .unwrap();
                            device.wait_idle().unwrap();
                        }
                        if frame >= WARMUP {
                            cpu_prep.push(prep_elapsed.as_secs_f64() * 1e6);
                        }
                        // Timestamps from the preceding submission are read when the slot restarts.
                        if frame > WARMUP {
                            let mut s = 0.0;
                            let mut t = 0.0;
                            let mut r = 0.0;
                            for pass in graph.gpu_pass_times() {
                                match pass.name {
                                    "2d shadows" => s += f64::from(pass.gpu_us),
                                    "2d light texture" => t += f64::from(pass.gpu_us),
                                    "2d" => r += f64::from(pass.gpu_us),
                                    _ => {}
                                }
                            }
                            gpu_shadow.push(s);
                            gpu_tex.push(t);
                            gpu_draw.push(r);
                            gpu_total.push(s + t + r);
                        }
                    }
                    println!(
                        "| {width}×{height} | {} | {} | {} | {:.1} | {:.1} | {:.1} | {:.1} | {:.1} |",
                        surface.label(),
                        case.label(),
                        mode.label(),
                        median(&mut cpu_prep),
                        median(&mut gpu_shadow),
                        median(&mut gpu_tex),
                        median(&mut gpu_draw),
                        median(&mut gpu_total),
                    );
                }
            }
        }
    }

    println!("\n### Quality comparison: Direct (reference) vs Texture (half-resolution)\n");
    println!(
        "| resolution | surface | lights | shadow | MAE (/255) | RMSE (/255) | p99 (/255) | Max (/255) | >2/255 % | >10/255 % |"
    );
    println!("|---|---|---|---|---:|---:|---:|---:|---:|---:|");

    let mut capture = |width: u32,
                       height: u32,
                       surface: SurfaceMode,
                       case: LightCase,
                       path: LightPath2d,
                       shadow: Shadow2d|
     -> Vec<u8> {
        let view = View2d::pixels(width, height);
        build_canvas(&mut canvas, width, height, &albedos, normal_tex, surface);
        build_lighting(&mut lighting, width, height, case, path, shadow, 0);
        // SAFETY: one-shot capture, waited on immediately.
        unsafe {
            d.reset_command_buffer(cmd, vk::CommandBufferResetFlags::empty())
                .unwrap();
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .unwrap();
        }
        ring.begin_slot(0);
        {
            // SAFETY: nothing is in flight.
            let mut fg = unsafe { graph.begin_slot(0, cmd) };
            let target =
                fg.create_texture("target", TextureDesc::new_2d(target_format, width, height));
            let out = fg.import_buffer(
                "readback",
                ImportedBuffer {
                    buffer: readback,
                    size: readback_max,
                    address: 0,
                    initial: BufferState::idle(),
                    final_state: Some(BufferState::host_read()),
                },
            );
            renderer
                .add_lit_pass(
                    &mut fg,
                    &mut ring,
                    &bindless,
                    &canvas,
                    &view,
                    target,
                    Some([0.0, 0.0, 0.0, 1.0]),
                    &mut lighting,
                )
                .unwrap();
            fg.add_pass("copy")
                .read(target, Access::TransferRead)
                .write(out, Access::TransferWrite)
                .execute(move |ctx| {
                    let region = vk::BufferImageCopy {
                        image_subresource: vk::ImageSubresourceLayers {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            mip_level: 0,
                            base_array_layer: 0,
                            layer_count: 1,
                        },
                        image_extent: vk::Extent3D {
                            width,
                            height,
                            depth: 1,
                        },
                        ..Default::default()
                    };
                    // SAFETY: graph manages image/buffer transitions.
                    unsafe {
                        ctx.device.cmd_copy_image_to_buffer(
                            ctx.cmd,
                            ctx.image(target),
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            ctx.buffer(out),
                            &[region],
                        );
                    }
                });
            fg.execute_with_bindless(&mut allocator, Some(&bindless))
                .unwrap();
        }
        // SAFETY: as above.
        unsafe {
            d.end_command_buffer(cmd).unwrap();
            let infos = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
            d.queue_submit2(
                device.graphics.raw,
                &[vk::SubmitInfo2::default().command_buffer_infos(&infos)],
                vk::Fence::null(),
            )
            .unwrap();
            device.wait_idle().unwrap();
        }
        let ptr = readback_mem.mapped_ptr().unwrap();
        let len = (width * height * 8) as usize;
        // SAFETY: GPU is idle; mapping covers `len`.
        unsafe { core::slice::from_raw_parts(ptr.as_ptr(), len) }.to_vec()
    };

    for &(width, height) in &[(1920u32, 1080u32), (640u32, 360u32)] {
        for &(surface, case, shadow) in &[
            (SurfaceMode::Flat, LightCase::Small8, Shadow2d::Hard),
            (SurfaceMode::Flat, LightCase::Small8, Shadow2d::Filtered),
            (SurfaceMode::Flat, LightCase::Small64, Shadow2d::Filtered),
            (SurfaceMode::Flat, LightCase::Large8, Shadow2d::Hard),
            (SurfaceMode::Flat, LightCase::Large8, Shadow2d::Filtered),
            (SurfaceMode::Flat, LightCase::Large64, Shadow2d::Filtered),
            (SurfaceMode::NormalFg, LightCase::Small8, Shadow2d::Filtered),
            (SurfaceMode::NormalFg, LightCase::Large8, Shadow2d::Filtered),
        ] {
            let direct = capture(width, height, surface, case, LightPath2d::Direct, shadow);
            let texture = capture(width, height, surface, case, LightPath2d::Texture, shadow);
            let q = compare_hdr_f16(&direct, &texture);
            println!(
                "| {width}×{height} | {} | {} | {shadow:?} | {:.3} | {:.3} | {:.2} | {:.1} | {:.2}% | {:.2}% |",
                surface.label(),
                case.label(),
                q.mae_srgb,
                q.rmse_srgb,
                q.p99_srgb,
                q.max_srgb,
                q.pct_gt2,
                q.pct_gt10,
            );
        }
    }
    println!();

    // SAFETY: GPU is idle.
    unsafe {
        renderer.destroy(&mut allocator);
        graph.destroy(&mut allocator, Some(&bindless));
        ring.destroy(&mut allocator);
        for tex in &mut textures {
            tex.destroy(&device, &mut allocator, &bindless, 0);
        }
        allocator.destroy_buffer(readback, readback_mem);
        d.destroy_command_pool(pool, None);
    }
}
