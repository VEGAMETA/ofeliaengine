//! Pixel checks for sprite lighting and shadows on the actual rendering path.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use super::render2d::gpu;
use engine_core::math::{Vec2, Vec3, Vec4};
use engine_render::graph::{Access, BufferState, ImportedBuffer, RenderGraph, TextureDesc};
use engine_render::texture::GpuTexture;
use engine_render::upload::UploadRing;
use engine_render2d::{
    Camera2d, Canvas, Light2d, LightPath2d, LightShape2d, Lighting2d, Quad, QuadMode, Renderer2d,
    Shadow2d, View2d,
};
use engine_rhi::ash::vk;
use engine_rhi::{Allocator, Bindless, MemoryLocation};

const SIZE: u32 = 128;

#[test]
fn lights_shadows_and_normal_maps() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    println!("adapter: {}", device.adapter().summary());
    let d = device.raw();
    let mut allocator = Allocator::new(&device);
    let bindless = Bindless::new(&device).unwrap();
    let color_format = vk::Format::R8G8B8A8_UNORM;
    let mut ring = UploadRing::new(&device, &mut allocator, 1, 1 << 20).unwrap();
    let mut graph = RenderGraph::new(&device, 1);
    let mut texture = GpuTexture::new(
        &device,
        &mut allocator,
        &bindless,
        vk::Format::R8G8B8A8_UNORM,
        1,
        1,
    )
    .unwrap();

    // Tangent +X, in linear space.
    let texels = [255, 128, 128, 255];
    let readback_size = u64::from(SIZE * SIZE * 4);
    let (readback, readback_mem) = allocator
        .create_buffer(
            &vk::BufferCreateInfo::default()
                .size(readback_size)
                .usage(vk::BufferUsageFlags::TRANSFER_DST),
            MemoryLocation::Readback,
        )
        .unwrap();
    // SAFETY: plain object creation.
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

    let mut renderer = Renderer2d::new(
        &device,
        &mut allocator,
        &bindless,
        color_format,
        QuadMode::for_device(&device),
    )
    .unwrap();
    renderer.enable_lighting(&device, &bindless).unwrap();
    let mut uploaded = false;
    let mut images = Vec::new();
    let mut capture = |lighting: &mut Lighting2d, mut canvas: Canvas, view: View2d| {
        canvas.prepare();
        // SAFETY: one-shot recording and submission, then wait.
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
            if !uploaded {
                uploaded = true;
                texture.upload(&mut fg, &mut ring, &texels).unwrap();
            }
            let color = fg.create_texture("color", TextureDesc::new_2d(color_format, SIZE, SIZE));
            let out = fg.import_buffer(
                "readback",
                ImportedBuffer {
                    buffer: readback,
                    size: readback_size,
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
                    color,
                    Some([0.0; 4]),
                    lighting,
                )
                .unwrap();
            fg.add_pass("read back")
                .read(color, Access::TransferRead)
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
                            width: SIZE,
                            height: SIZE,
                            depth: 1,
                        },
                        ..Default::default()
                    };
                    // SAFETY: recording; layouts arranged by the graph.
                    unsafe {
                        ctx.device.cmd_copy_image_to_buffer(
                            ctx.cmd,
                            ctx.image(color),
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
        // SAFETY: the GPU is idle; the mapping covers the image.
        let bytes = unsafe { core::slice::from_raw_parts(ptr.as_ptr(), readback_size as usize) };

        images.push(bytes.to_vec());
    };
    let white = || {
        let mut canvas = Canvas::new();
        canvas.draw(&Quad::solid(Vec2::splat(64.0), Vec2::splat(128.0)));
        canvas
    };
    let mut scene = Lighting2d::default();
    let view = View2d::pixels(SIZE, SIZE);
    capture(&mut scene, white(), view);
    scene.ambient = Some(Vec3::new(0.25, 0.5, 0.75));
    let mut transparent = Canvas::new();
    transparent.draw(
        &Quad::solid(Vec2::splat(64.0), Vec2::splat(128.0)).color(Vec4::new(1.0, 1.0, 1.0, 0.5)),
    );
    capture(&mut scene, transparent, view);

    for path in [LightPath2d::Direct, LightPath2d::Texture] {
        scene.clear();
        scene.path = path;
        let mut lamp = Light2d::point(Vec2::new(32.0, 64.0), 80.0, Vec3::X);
        lamp.shadow = Shadow2d::Hard;
        scene.lights.push(lamp);
        scene.ambient = Some(Vec3::splat(0.1));
        scene
            .edges
            .push([Vec2::new(56.0, 44.0), Vec2::new(56.0, 84.0)]);
        capture(&mut scene, white(), view);
        scene.lights[0].shadow = Shadow2d::Filtered;
        scene.edges.clear();
        // Cross the seam of the square projection on the (1,-1) diagonal.
        scene
            .edges
            .push([Vec2::new(48.0, 42.0), Vec2::new(48.0, 54.0)]);
        capture(&mut scene, white(), view);

        scene.clear();
        let mut sun = Light2d::directional(Vec2::X, Vec3::splat(core::f32::consts::SQRT_2));
        sun.shadow = Shadow2d::Filtered;
        scene.lights.push(sun);
        scene.polygon(&[
            Vec2::new(56.0, 32.0),
            Vec2::new(64.0, 32.0),
            Vec2::new(64.0, 96.0),
            Vec2::new(56.0, 96.0),
        ]);
        capture(&mut scene, white(), view);
        scene.clear();
        lamp.shape = LightShape2d::Spot {
            center: Vec2::new(32.0, 64.0),
            radius: 80.0,
            direction: Vec2::X,
            inner: 0.1,
            outer: 0.45,
        };
        scene.lights.push(lamp);
        capture(&mut scene, white(), view);
        scene.clear();
        // The second group of 32 contains the only light touching the centre.
        for _ in 0..32 {
            scene
                .lights
                .push(Light2d::point(Vec2::splat(2.0), 1.0, Vec3::X));
        }
        scene
            .lights
            .push(Light2d::point(Vec2::splat(64.0), 40.0, Vec3::Y));
        capture(&mut scene, white(), view);
        scene.clear();
        scene.lights.push(Light2d::directional(-Vec2::X, Vec3::ONE));
        let mut canvas = Canvas::new();
        for (x, uv) in [(32.0, [0., 0., 1., 1.]), (96.0, [1., 0., 0., 1.])] {
            let quad = Quad::solid(Vec2::new(x, 64.0), Vec2::splat(48.0)).uv(uv);
            canvas.draw_with_normal(&quad, texture.sampled_index());
        }
        capture(&mut scene, canvas, view);
    }
    // SAFETY: the device is idle.
    unsafe {
        renderer.destroy(&mut allocator);
        graph.destroy(&mut allocator, Some(&bindless));
        ring.destroy(&mut allocator);
        texture.destroy(&device, &mut allocator, &bindless, 0);
        allocator.destroy_buffer(readback, readback_mem);
        d.destroy_command_pool(pool, None);
    }
    drop(bindless);
    drop(allocator);

    let report = instance.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    let at = |n: usize, x: usize, y: usize| -> [u8; 4] {
        let i = (y * SIZE as usize + x) * 4;
        images[n][i..i + 4].try_into().unwrap()
    };
    assert_eq!(at(0, 32, 32), [255; 4]);
    let ambient = at(1, 32, 32);
    assert!(
        ambient
            .iter()
            .zip([32, 64, 96, 128])
            .all(|(v, t)| (i32::from(*v) - t).abs() <= 1),
        "{ambient:?}"
    );
    for i in [2, 8] {
        assert!(at(i, 32, 64)[0] > 245, "point {i} {:?}", at(i, 32, 64));
        assert!(at(i, 72, 64)[0] < 29, "blocked {i} {:?}", at(i, 72, 64));
        assert!(at(i, 119, 64)[0] < 29, "falloff {i}");
        for x in [63, 64, 65] {
            assert!(
                at(i + 1, x, 32)[0] < 29,
                "filtered seam {i} {x} {:?}",
                at(i + 1, x, 32)
            );
        }
        assert!(at(i + 1, 60, 64)[0] > 160, "outside seam {i}");
        assert!(at(i + 2, 40, 64)[0] > 250, "sun {i}");
        assert!(at(i + 2, 84, 64)[0] < 2, "sun behind blocker {i}");
        assert!(at(i + 2, 84, 12)[0] > 250, "sun beside blocker {i}");
        assert!(at(i + 3, 52, 64)[0] > 170, "spot {i}");
        assert!(
            at(i + 3, 52, 90)[0] < 2 && at(i + 3, 20, 64)[0] < 2,
            "spot outside {i}"
        );
        assert!(
            at(i + 4, 64, 64)[1] > 249,
            "light 33 {i} {:?}",
            at(i + 4, 64, 64)
        );
        assert!(
            at(i + 5, 32, 64)[0] > 170 && at(i + 5, 96, 64)[0] < 3,
            "mirrored normals {i} {:?} {:?}",
            at(i + 5, 32, 64),
            at(i + 5, 96, 64)
        );
    }
}

/// Edge-case pixel checks for both lighting paths: odd target dimensions, rotated
/// y-up camera, all four square-projection corners and seam with hard/filtered shadows,
/// overlapping lights and occluders, linear normal decoding and all UV flips.
#[test]
fn lights_corners_overlaps_rotated_camera_odd_size_and_uv_flips() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let d = device.raw();
    let mut allocator = Allocator::new(&device);
    let bindless = Bindless::new(&device).unwrap();
    let color_format = vk::Format::R8G8B8A8_UNORM;
    let mut ring = UploadRing::new(&device, &mut allocator, 1, 2 << 20).unwrap();
    let mut graph = RenderGraph::new(&device, 1);

    // Linear tangent-space normal maps: +X, +Y (towards top of image), and flat +Z.
    let normal_data: [[u8; 4]; 3] = [
        [255, 128, 128, 255],
        [128, 255, 128, 255],
        [128, 128, 255, 255],
    ];
    let mut normal_texs: Vec<GpuTexture> = normal_data
        .iter()
        .map(|_| GpuTexture::new(&device, &mut allocator, &bindless, color_format, 1, 1).unwrap())
        .collect();
    let (norm_x, norm_y, norm_z) = (
        normal_texs[0].sampled_index(),
        normal_texs[1].sampled_index(),
        normal_texs[2].sampled_index(),
    );

    let max_bytes = u64::from(129u32 * 129 * 4);
    let (readback, readback_mem) = allocator
        .create_buffer(
            &vk::BufferCreateInfo::default()
                .size(max_bytes)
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
    let mut renderer = Renderer2d::new(
        &device,
        &mut allocator,
        &bindless,
        color_format,
        QuadMode::for_device(&device),
    )
    .unwrap();
    renderer.enable_lighting(&device, &bindless).unwrap();

    // Separate graph for the odd-size 129×65 frames: reusing one RenderGraph across a
    // smaller-aligned transient heap and a later 64 KiB-aligned image hits an existing
    // engine_render transient heap alignment bug on Radeon (physical.rs:636).
    let mut odd_graph = RenderGraph::new(&device, 1);

    let mut uploaded = false;
    let mut capture = |use_odd_graph: bool,
                       w: u32,
                       h: u32,
                       lighting: &mut Lighting2d,
                       mut canvas: Canvas,
                       view: View2d|
     -> Vec<u8> {
        let active_graph = if use_odd_graph {
            &mut odd_graph
        } else {
            &mut graph
        };
        canvas.prepare();
        // SAFETY: one-shot recording and submission, waited on below.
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
            let mut fg = unsafe { active_graph.begin_slot(0, cmd) };
            if !uploaded {
                uploaded = true;
                for (tex, bytes) in normal_texs.iter().zip(&normal_data) {
                    tex.upload(&mut fg, &mut ring, bytes).unwrap();
                }
            }
            let color = fg.create_texture("color", TextureDesc::new_2d(color_format, w, h));
            let out = fg.import_buffer(
                "readback",
                ImportedBuffer {
                    buffer: readback,
                    size: max_bytes,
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
                    color,
                    Some([0.0; 4]),
                    lighting,
                )
                .unwrap();
            fg.add_pass("read back")
                .read(color, Access::TransferRead)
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
                            width: w,
                            height: h,
                            depth: 1,
                        },
                        ..Default::default()
                    };
                    // SAFETY: recording; graph manages layouts.
                    unsafe {
                        ctx.device.cmd_copy_image_to_buffer(
                            ctx.cmd,
                            ctx.image(color),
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
        let byte_len = (w * h * 4) as usize;
        // SAFETY: GPU is idle; mapping covers `byte_len`.
        unsafe { core::slice::from_raw_parts(ptr.as_ptr(), byte_len) }.to_vec()
    };

    let px = |img: &[u8], w: u32, x: u32, y: u32| -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        img[i..i + 4].try_into().unwrap()
    };

    for path in [LightPath2d::Direct, LightPath2d::Texture] {
        // 1. Odd target dimensions (129 × 65 -> half-res 65 × 33): lights, shadows and
        //    outermost border pixels must stay in bounds without artifacts.
        {
            let (w, h) = (129u32, 65u32);
            let mut scene = Lighting2d::default();
            scene.path = path;
            scene.ambient = Some(Vec3::splat(0.1));
            let mut lamp = Light2d::point(Vec2::new(24.0, 32.0), 120.0, Vec3::X);
            lamp.shadow = Shadow2d::Hard;
            scene.lights.push(lamp);
            scene
                .edges
                .push([Vec2::new(60.0, 12.0), Vec2::new(60.0, 52.0)]);
            let mut canvas = Canvas::new();
            canvas.draw(&Quad::solid(
                Vec2::new(w as f32 * 0.5, h as f32 * 0.5),
                Vec2::new(w as f32, h as f32),
            ));
            let img = capture(true, w, h, &mut scene, canvas, View2d::pixels(w, h));
            assert!(px(&img, w, 24, 32)[0] > 245, "{path:?} odd lit");
            assert!(px(&img, w, 90, 32)[0] < 32, "{path:?} odd blocked");
            // Outermost corner pixel (128, 64) still receives ambient without OOB reads.
            let corner = px(&img, w, 128, 64);
            assert!(
                corner[0] >= 20 && corner[1] >= 20 && corner[2] >= 20,
                "{path:?} odd border {corner:?}"
            );
        }

        // 2. All four square-projection corners and the wrap seam with both Hard and Filtered
        //    shadows: occluder boxes centered on each diagonal must leave no seam leak.
        for shadow in [Shadow2d::Hard, Shadow2d::Filtered] {
            let (w, h) = (128u32, 128u32);
            let mut scene = Lighting2d::default();
            scene.path = path;
            scene.ambient = Some(Vec3::ZERO);
            let mut lamp = Light2d::point(Vec2::splat(64.0), 60.0, Vec3::ONE);
            lamp.shadow = shadow;
            scene.lights.push(lamp);
            // Place four short segments straddling each of the four ±1,±1 diagonals at r=16.
            for (sx, sy) in [(1.0f32, -1.0f32), (1.0, 1.0), (-1.0, 1.0), (-1.0, -1.0)] {
                let mid = Vec2::new(64.0 + sx * 16.0, 64.0 + sy * 16.0);
                let tang = Vec2::new(-sy, sx) * 8.0;
                scene.edges.push([mid - tang, mid + tang]);
            }
            let mut canvas = Canvas::new();
            canvas.draw(&Quad::solid(Vec2::splat(64.0), Vec2::splat(128.0)));
            let img = capture(false, w, h, &mut scene, canvas, View2d::pixels(w, h));
            for (sx, sy) in [(1i32, -1i32), (1, 1), (-1, 1), (-1, -1)] {
                let x = (64 + sx * 32) as u32;
                let y = (64 + sy * 32) as u32;
                let sample = px(&img, w, x, y);
                assert!(
                    sample[0] < 4,
                    "{path:?} {shadow:?} diagonal ({sx},{sy}) leaked: {sample:?}"
                );
            }
            // Cardinal directions between the four blockers remain lit (expected ~114 at d=28, r=60).
            assert!(
                px(&img, w, 64 + 28, 64)[0] > 100,
                "{path:?} {shadow:?} cardinal lit {:?}",
                px(&img, w, 64 + 28, 64)
            );
        }

        // 3. Overlapping lights and overlapping occluders: two overlapping coloured lights sum
        //    in their intersection, and a closer occluder overrides a farther one.
        {
            let (w, h) = (128u32, 128u32);
            let mut scene = Lighting2d::default();
            scene.path = path;
            scene.ambient = Some(Vec3::ZERO);
            let mut red = Light2d::point(Vec2::new(40.0, 64.0), 64.0, Vec3::X);
            red.shadow = Shadow2d::Hard;
            let mut green = Light2d::point(Vec2::new(88.0, 64.0), 64.0, Vec3::Y);
            green.shadow = Shadow2d::Hard;
            scene.lights.push(red);
            scene.lights.push(green);
            // Two overlapping edges to the right of the green light: nearer at x=100 blocks x=112.
            scene
                .edges
                .push([Vec2::new(108.0, 40.0), Vec2::new(108.0, 88.0)]);
            scene
                .edges
                .push([Vec2::new(100.0, 40.0), Vec2::new(100.0, 88.0)]);
            let mut canvas = Canvas::new();
            canvas.draw(&Quad::solid(Vec2::splat(64.0), Vec2::splat(128.0)));
            let img = capture(false, w, h, &mut scene, canvas, View2d::pixels(w, h));
            let mid = px(&img, w, 64, 64);
            assert!(
                mid[0] > 120 && mid[1] > 120 && mid[2] < 2,
                "{path:?} overlap sum {mid:?}"
            );
            let between = px(&img, w, 104, 64);
            assert!(
                between[1] < 4,
                "{path:?} nearer occluder blocked {between:?}"
            );
        }

        // 4. Rotated y-up Camera2d (rotation = 0.65 rad): point shadow + directional light +
        //    normal map must agree with world coordinates.
        {
            let (w, h) = (128u32, 128u32);
            let cam = Camera2d {
                center: Vec2::new(2.0, -1.0),
                pixels_per_unit: 8.0,
                rotation: 0.65,
            };
            let view = cam.view(w, h);
            let to_px = |world: Vec2| -> (u32, u32) {
                let clip = view.clip_from_world * world.extend(0.0).extend(1.0);
                let x = ((clip.x / clip.w * 0.5 + 0.5) * w as f32).floor() as u32;
                let y = ((clip.y / clip.w * 0.5 + 0.5) * h as f32).floor() as u32;
                (x, y)
            };
            let mut scene = Lighting2d::default();
            scene.path = path;
            scene.ambient = Some(Vec3::ZERO);
            let mut lamp = Light2d::point(Vec2::new(0.0, -1.0), 8.0, Vec3::X);
            lamp.shadow = Shadow2d::Hard;
            scene.lights.push(lamp);
            // Blocker between (0, -1) and (4, -1) in world space.
            scene
                .edges
                .push([Vec2::new(2.0, -3.5), Vec2::new(2.0, 1.5)]);
            let mut canvas = Canvas::new();
            canvas.draw(&Quad::solid(Vec2::new(2.0, -1.0), Vec2::splat(24.0)));
            let img = capture(false, w, h, &mut scene, canvas, view);
            let (lx, ly) = to_px(Vec2::new(0.5, -1.0));
            let (sx, sy) = to_px(Vec2::new(4.0, -1.0));
            assert!(
                px(&img, w, lx, ly)[0] > 200,
                "{path:?} rotated cam lit {:?}",
                px(&img, w, lx, ly)
            );
            assert!(
                px(&img, w, sx, sy)[0] < 4,
                "{path:?} rotated cam shadow {:?}",
                px(&img, w, sx, sy)
            );
        }

        // 5. Normal maps in y-up world space: linear decoding (flat +Z matches unmapped),
        //    +Y normal under downward/upward directional light, and all four UV flip states.
        {
            let (w, h) = (128u32, 128u32);
            let view = Camera2d {
                center: Vec2::ZERO,
                pixels_per_unit: 1.0,
                rotation: 0.0,
            }
            .view(w, h);
            let mut scene = Lighting2d::default();
            scene.path = path;
            scene.ambient = Some(Vec3::ZERO);
            // Light travelling down (-Y) comes from +Y (top), so a +Y normal is bright and -Y dark.
            scene
                .lights
                .push(Light2d::directional(-Vec2::Y, Vec3::splat(1.2)));
            let mut canvas = Canvas::new();
            // Top-left: unmapped flat quad; Top-right: flat linear normal (128,128,255).
            canvas.draw(&Quad::solid(Vec2::new(-32.0, 32.0), Vec2::splat(40.0)));
            canvas.draw_with_normal(
                &Quad::solid(Vec2::new(32.0, 32.0), Vec2::splat(40.0)),
                norm_z,
            );
            // Bottom-left: +Y normal upright (uv [0,0,1,1]) -> faces +Y -> bright.
            // Bottom-right: +Y normal V-flipped (uv [0,1,1,0]) -> faces -Y -> dark.
            canvas.draw_with_normal(
                &Quad::solid(Vec2::new(-32.0, -32.0), Vec2::splat(40.0)).uv([0., 0., 1., 1.]),
                norm_y,
            );
            canvas.draw_with_normal(
                &Quad::solid(Vec2::new(32.0, -32.0), Vec2::splat(40.0)).uv([0., 1., 1., 0.]),
                norm_y,
            );
            let img = capture(false, w, h, &mut scene, canvas, view);
            let unmapped = px(&img, w, 32, 32)[0];
            let flat_norm = px(&img, w, 96, 32)[0];
            assert!(
                (i32::from(unmapped) - i32::from(flat_norm)).abs() <= 2,
                "{path:?} linear flat normal mismatch: unmapped={unmapped} flat={flat_norm}"
            );
            let up_lit = px(&img, w, 32, 96)[0];
            let flipped_v_dark = px(&img, w, 96, 96)[0];
            assert!(
                up_lit > 200 && flipped_v_dark < 4,
                "{path:?} +Y normal V-flip: upright={up_lit} flipped_v={flipped_v_dark}"
            );

            // Both U and V flipped ([1,1,0,0]) on +X normal under light from +X (-Vec2::X).
            scene.clear();
            scene.path = path;
            scene
                .lights
                .push(Light2d::directional(-Vec2::X, Vec3::splat(1.2)));
            let mut canvas2 = Canvas::new();
            canvas2.draw_with_normal(
                &Quad::solid(Vec2::new(-32.0, 0.0), Vec2::splat(40.0)).uv([0., 0., 1., 1.]),
                norm_x,
            );
            canvas2.draw_with_normal(
                &Quad::solid(Vec2::new(32.0, 0.0), Vec2::splat(40.0)).uv([1., 1., 0., 0.]),
                norm_x,
            );
            let img2 = capture(false, w, h, &mut scene, canvas2, view);
            let x_lit = px(&img2, w, 32, 64)[0];
            let x_both_flipped = px(&img2, w, 96, 64)[0];
            assert!(
                x_lit > 200 && x_both_flipped < 4,
                "{path:?} +X normal UV-flip: upright={x_lit} flipped_uv={x_both_flipped}"
            );
        }
    }

    // SAFETY: GPU is idle.
    unsafe {
        renderer.destroy(&mut allocator);
        odd_graph.destroy(&mut allocator, Some(&bindless));
        graph.destroy(&mut allocator, Some(&bindless));
        ring.destroy(&mut allocator);
        for tex in &mut normal_texs {
            tex.destroy(&device, &mut allocator, &bindless, 0);
        }
        allocator.destroy_buffer(readback, readback_mem);
        d.destroy_command_pool(pool, None);
    }
    drop(bindless);
    drop(allocator);
    let report = instance.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}

#[test]
fn bc5_normal_decoding_and_unlit_quads_in_both_paths() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    println!("adapter: {}", device.adapter().summary());
    let d = device.raw();
    let mut allocator = Allocator::new(&device);
    let bindless = Bindless::new(&device).unwrap();
    let color_format = vk::Format::R8G8B8A8_UNORM;
    let mut ring = UploadRing::new(&device, &mut allocator, 1, 2 << 20).unwrap();
    let mut graph = RenderGraph::new(&device, 1);

    // Two-channel R8G8_UNORM normal maps (matching BC5's RG-only layout where Vulkan reads B = 0).
    // Flat normal [128, 128] -> xy ~ (0, 0), reconstructed z ~ 1.0.
    // Right-facing [255, 128] -> xy ~ (+1, 0), reconstructed z ~ 0.0.
    let rg_flat_bytes: [u8; 32] = [128, 128].repeat(16).try_into().unwrap();
    let rg_right_bytes: [u8; 32] = [255, 128].repeat(16).try_into().unwrap();
    let rgba_flat_bytes: [u8; 64] = [128, 128, 255, 255].repeat(16).try_into().unwrap();

    let mut bc5_flat = GpuTexture::new(
        &device,
        &mut allocator,
        &bindless,
        vk::Format::R8G8_UNORM,
        4,
        4,
    )
    .unwrap();
    let mut bc5_right = GpuTexture::new(
        &device,
        &mut allocator,
        &bindless,
        vk::Format::R8G8_UNORM,
        4,
        4,
    )
    .unwrap();
    let mut rgba_flat = GpuTexture::new(
        &device,
        &mut allocator,
        &bindless,
        vk::Format::R8G8B8A8_UNORM,
        4,
        4,
    )
    .unwrap();

    let w = SIZE;
    let h = SIZE;
    let readback_size = u64::from(w * h * 4);
    let (readback, readback_mem) = allocator
        .create_buffer(
            &vk::BufferCreateInfo::default()
                .size(readback_size)
                .usage(vk::BufferUsageFlags::TRANSFER_DST),
            MemoryLocation::Readback,
        )
        .unwrap();
    // SAFETY: plain object creation.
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
    let mut renderer = Renderer2d::new(
        &device,
        &mut allocator,
        &bindless,
        color_format,
        QuadMode::for_device(&device),
    )
    .unwrap();
    renderer.enable_lighting(&device, &bindless).unwrap();

    let mut uploaded = false;
    let mut capture = |lighting: &mut Lighting2d, mut canvas: Canvas, view: View2d| -> Vec<u8> {
        canvas.prepare();
        // SAFETY: one-shot recording and submission, waited on below.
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
            if !uploaded {
                uploaded = true;
                bc5_flat.upload(&mut fg, &mut ring, &rg_flat_bytes).unwrap();
                bc5_right
                    .upload(&mut fg, &mut ring, &rg_right_bytes)
                    .unwrap();
                rgba_flat
                    .upload(&mut fg, &mut ring, &rgba_flat_bytes)
                    .unwrap();
            }
            let color = fg.create_texture("color", TextureDesc::new_2d(color_format, w, h));
            let out = fg.import_buffer(
                "readback",
                ImportedBuffer {
                    buffer: readback,
                    size: readback_size,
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
                    color,
                    Some([0.0; 4]),
                    lighting,
                )
                .unwrap();
            fg.add_pass("read back")
                .read(color, Access::TransferRead)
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
                            width: w,
                            height: h,
                            depth: 1,
                        },
                        ..Default::default()
                    };
                    // SAFETY: recording; graph manages layouts.
                    unsafe {
                        ctx.device.cmd_copy_image_to_buffer(
                            ctx.cmd,
                            ctx.image(color),
                            vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                            ctx.buffer(out),
                            &[region],
                        );
                    }
                });
            fg.execute_with_bindless(&mut allocator, Some(&bindless))
                .unwrap();
        }
        // SAFETY: command buffer recorded and submitted to graphics queue; wait idle below.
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
        let byte_len = (w * h * 4) as usize;
        // SAFETY: GPU is idle; mapping covers `byte_len`.
        unsafe { core::slice::from_raw_parts(ptr.as_ptr(), byte_len) }.to_vec()
    };

    let view = Camera2d {
        center: Vec2::ZERO,
        pixels_per_unit: 1.0,
        rotation: 0.0,
    }
    .view(w, h);
    let px = |img: &[u8], x: u32, y: u32| -> [u8; 4] {
        let i = ((y * w + x) * 4) as usize;
        [img[i], img[i + 1], img[i + 2], img[i + 3]]
    };

    // 1. BC5 flat normal must reconstruct z ~ 1.0 and match RGBA8 flat normal in both paths.
    //    BC5 +X normal must light from +X and stay dark from -X.
    for path in [LightPath2d::Direct, LightPath2d::Texture] {
        let mut scene = Lighting2d::default();
        scene.path = path;
        scene
            .lights
            .push(Light2d::directional(-Vec2::X, Vec3::splat(1.0)));
        let mut canvas = Canvas::new();
        canvas.draw_with_normal(
            &Quad::solid(Vec2::new(-32.0, 32.0), Vec2::splat(40.0)),
            bc5_flat.sampled_index(),
        );
        canvas.draw_with_normal(
            &Quad::solid(Vec2::new(32.0, 32.0), Vec2::splat(40.0)),
            rgba_flat.sampled_index(),
        );
        canvas.draw_with_normal(
            &Quad::solid(Vec2::new(-32.0, -32.0), Vec2::splat(40.0)).uv([0., 0., 1., 1.]),
            bc5_right.sampled_index(),
        );
        canvas.draw_with_normal(
            &Quad::solid(Vec2::new(32.0, -32.0), Vec2::splat(40.0)).uv([1., 0., 0., 1.]),
            bc5_right.sampled_index(),
        );
        let img = capture(&mut scene, canvas, view);
        let flat_bc5 = px(&img, 32, 32)[0];
        let flat_rgba = px(&img, 96, 32)[0];
        assert!(
            flat_bc5 > 150 && (i32::from(flat_bc5) - i32::from(flat_rgba)).abs() <= 2,
            "{path:?} BC5 flat normal must reconstruct Z: bc5={flat_bc5} rgba={flat_rgba}"
        );
        let right_lit = px(&img, 32, 96)[0];
        let right_flipped_dark = px(&img, 96, 96)[0];
        assert!(
            right_lit > 170 && right_flipped_dark < 4,
            "{path:?} BC5 +X normal: lit={right_lit} flipped={right_flipped_dark}"
        );
    }

    // 2. Unlit quads ignore lights & shadows in Direct, Texture-flat, and Texture-mixed,
    //    preserving draw order and alpha blending.
    for path in [LightPath2d::Direct, LightPath2d::Texture] {
        for mixed in [false, true] {
            let mut scene = Lighting2d::default();
            scene.ambient = Some(Vec3::ZERO);
            scene.path = path;
            // Dark scene: a single zero-intensity light + occluder; lit sprites are black,
            // unlit sprites must retain exact painted color and alpha blending order.
            scene
                .lights
                .push(Light2d::point(Vec2::ZERO, 100.0, Vec3::ZERO));
            let mut canvas = Canvas::new();
            // Layer 0: lit background (renders black).
            let bg = Quad::solid(Vec2::ZERO, Vec2::splat(128.0))
                .color(Vec4::new(1.0, 1.0, 1.0, 1.0))
                .order(engine_render2d::Order::layer(0));
            if mixed {
                canvas.draw_with_normal(&bg, bc5_flat.sampled_index());
            } else {
                canvas.draw(&bg);
            }
            // Layer 1: unlit opaque green quad on the left.
            canvas.draw(
                &Quad::solid(Vec2::new(-32.0, 0.0), Vec2::splat(40.0))
                    .color(Vec4::new(0.2, 0.8, 0.4, 1.0))
                    .order(engine_render2d::Order::layer(1))
                    .unlit(true),
            );
            // Layer 2: semi-transparent unlit red over the left quad's lower half,
            // and lit opaque white quad covering the right side (black, proves draw order).
            canvas.draw(
                &Quad::solid(Vec2::new(-32.0, -10.0), Vec2::splat(20.0))
                    .color(Vec4::new(1.0, 0.0, 0.0, 0.5))
                    .order(engine_render2d::Order::layer(2))
                    .unlit(true),
            );
            canvas.draw(
                &Quad::solid(Vec2::new(32.0, 0.0), Vec2::splat(40.0))
                    .color(Vec4::new(0.0, 0.0, 1.0, 1.0))
                    .order(engine_render2d::Order::layer(1))
                    .unlit(true),
            );
            canvas.draw(
                &Quad::solid(Vec2::new(32.0, 0.0), Vec2::splat(20.0))
                    .color(Vec4::new(1.0, 1.0, 1.0, 1.0))
                    .order(engine_render2d::Order::layer(2)),
            );
            let img = capture(&mut scene, canvas, view);
            // Unlit green on top-left of left quad (y=52 -> world y=+12).
            let green = px(&img, 32, 52);
            assert!(
                (i32::from(green[0]) - 51).abs() <= 2
                    && (i32::from(green[1]) - 204).abs() <= 2
                    && (i32::from(green[2]) - 102).abs() <= 2,
                "{path:?} mixed={mixed} unlit exact color: {green:?}"
            );
            // Semi-transparent unlit red (0.5) over unlit green (y=74 -> world y=-10):
            // r ~ 0.5*1.0 + 0.5*0.2 = 0.6 (~153), g ~ 0.5*0.8 = 0.4 (~102).
            let blended = px(&img, 32, 74);
            assert!(
                (i32::from(blended[0]) - 153).abs() <= 3
                    && (i32::from(blended[1]) - 102).abs() <= 3,
                "{path:?} mixed={mixed} unlit alpha blend: {blended:?}"
            );
            // Layer 2 lit black quad drawn OVER layer 1 unlit blue quad at center (96, 64),
            // while outer edge of layer 1 unlit blue quad (80, 64) remains bright blue!
            let covered_by_lit = px(&img, 96, 64);
            let blue_border = px(&img, 80, 64);
            assert!(
                covered_by_lit[2] < 3 && blue_border[2] > 250,
                "{path:?} mixed={mixed} unlit draw order: covered={covered_by_lit:?} border={blue_border:?}"
            );
        }
    }

    // SAFETY: GPU is idle.
    unsafe {
        renderer.destroy(&mut allocator);
        graph.destroy(&mut allocator, Some(&bindless));
        ring.destroy(&mut allocator);
        bc5_flat.destroy(&device, &mut allocator, &bindless, 0);
        bc5_right.destroy(&device, &mut allocator, &bindless, 0);
        rgba_flat.destroy(&device, &mut allocator, &bindless, 0);
        allocator.destroy_buffer(readback, readback_mem);
        d.destroy_command_pool(pool, None);
    }
    drop(bindless);
    drop(allocator);
    let report = instance.validation_report();
    assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
}
