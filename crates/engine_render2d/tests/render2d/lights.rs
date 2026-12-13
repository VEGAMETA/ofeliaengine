//! Pixel checks for sprite lighting and shadows on the actual rendering path.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use super::render2d::gpu;
use engine_core::math::{Vec2, Vec3, Vec4};
use engine_render::graph::{Access, BufferState, ImportedBuffer, RenderGraph, TextureDesc};
use engine_render::texture::GpuTexture;
use engine_render::upload::UploadRing;
use engine_render2d::{
    Canvas, Light2d, LightPath2d, LightShape2d, Lighting2d, Quad, QuadMode, Renderer2d, Shadow2d,
    View2d,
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
