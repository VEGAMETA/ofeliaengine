//! Streaming textures into the texture pool (ADR 0057), under the validation layer with
//! synchronization validation: levels uploaded from the staging ring in any order, the
//! texture resident from its smallest level up (a new bindless index each time a larger
//! level joins), the data in the image as uploaded, and the ring's memory lent, full, and
//! reused once the frames copying from it have finished.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use crate::graph::{Access, BufferState, ImportedBuffer, RenderGraph};
use crate::texture_pool::{
    LEVEL_ALIGN, MipFade, STAGING_ALIGN, StagingSpan, TextureError, TextureFormat, TextureId,
    TexturePool,
};
use engine_rhi::ash::vk;
use engine_rhi::{
    AdapterPreference, Allocation, Allocator, Bindless, Device, Instance, InstanceDesc,
    MemoryLocation,
};

/// A 32 × 32 RGBA8 texture: 6 levels.
const SIZE: u32 = 32;
const LEVELS: u32 = 6;

fn gpu() -> Option<(Instance, Device)> {
    gpu_with_validation(true)
}

fn gpu_with_validation(validation: bool) -> Option<(Instance, Device)> {
    let required = std::env::var("ENGINE_REQUIRE_GPU").is_ok_and(|v| v == "1");
    let attempt = || -> Result<(Instance, Device), engine_rhi::RhiError> {
        let instance = Instance::new(&InstanceDesc {
            app_name: String::from("engine_render streaming test"),
            validation,
            debug_utils: true,
            surface: false,
            headless_surface: false,
            sync_validation: validation,
        })?;
        let preference =
            AdapterPreference::from_env().unwrap_or(AdapterPreference::HighPerformance);
        let adapter = instance.select_adapter(&preference)?;
        let device = Device::new(&instance, &adapter)?;
        Ok((instance, device))
    };
    match attempt() {
        Ok(pair) => Some(pair),
        Err(e) if !required => {
            println!("skipping GPU test (set ENGINE_REQUIRE_GPU=1 to make this an error): {e}");
            None
        }
        Err(e) => panic!("GPU required but unavailable: {e}"),
    }
}

fn level_side(k: u32) -> u32 {
    (SIZE >> k).max(1)
}

/// Texel (x, y) of level k: (k, x, y, 200).
fn level(k: u32) -> Vec<u8> {
    let s = level_side(k);
    (0..s * s)
        .flat_map(|i| [k as u8, (i % s) as u8, (i / s) as u8, 200])
        .collect()
}

/// Levels `first..first + count` as a staging span holds them: each padded to 16 bytes.
fn packed(first: u32, count: u32) -> Vec<u8> {
    let mut out = Vec::new();
    for k in first..first + count {
        out.extend(level(k));
        out.resize(out.len().next_multiple_of(LEVEL_ALIGN as usize), 0);
    }
    out
}

struct Harness {
    instance: Instance,
    device: Device,
    allocator: Allocator,
    bindless: Bindless,
    pool: TexturePool,
    graph: RenderGraph,
    command_pool: vk::CommandPool,
    cmd: vk::CommandBuffer,
    readback: vk::Buffer,
    readback_memory: Option<Allocation>,
    frame_number: u64,
    cpu: std::time::Duration,
}

/// Bytes of every level, back to back (for the readback).
fn all_levels_bytes() -> u64 {
    (0..LEVELS)
        .map(|k| u64::from(level_side(k).pow(2) * 4))
        .sum()
}

impl Harness {
    fn new(instance: Instance, device: Device, staging: u64) -> Self {
        let mut allocator = Allocator::new(&device);
        let bindless = Bindless::new(&device).unwrap();
        let mut pool = TexturePool::new(&device, 1 << 20, 1);
        pool.set_staging_size(staging);
        // Uploads and copies are what these tests check: levels show at once (a fade
        // would change the bindless index on the wall clock's time).
        pool.set_mip_fade(None);
        let graph = RenderGraph::new(&device, 1);
        let (readback, readback_memory) = allocator
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(all_levels_bytes())
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                MemoryLocation::Readback,
            )
            .unwrap();
        let d = device.raw();
        // SAFETY: plain object creation.
        let (command_pool, cmd) = unsafe {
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
        Self {
            instance,
            device,
            allocator,
            bindless,
            pool,
            graph,
            command_pool,
            cmd,
            readback,
            readback_memory: Some(readback_memory),
            frame_number: 0,
            cpu: std::time::Duration::ZERO,
        }
    }

    fn span(&mut self, bytes: u64) -> Option<StagingSpan> {
        self.pool.staging(&mut self.allocator, bytes).unwrap()
    }

    /// Fills a span with `data`.
    fn filled(&mut self, data: &[u8]) -> StagingSpan {
        let mut span = self.span(data.len() as u64).unwrap();
        span.bytes_mut()[..data.len()].copy_from_slice(data);
        span
    }

    /// One frame: the pool's uploads, and with `read`, every level of `read` copied back.
    fn frame(&mut self, read: Option<TextureId>) -> Option<Vec<u8>> {
        self.frame_from(read.map(|id| (id, 0)))
    }

    /// One frame; with `read`, the levels from `base` (the first its image holds) on.
    fn frame_from(&mut self, read: Option<(TextureId, u32)>) -> Option<Vec<u8>> {
        let Self {
            device,
            allocator,
            bindless,
            pool,
            graph,
            cmd,
            readback,
            readback_memory,
            frame_number,
            ..
        } = self;
        let (d, cmd) = (device.raw(), *cmd);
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
        *frame_number += 1;
        {
            // SAFETY: nothing is in flight.
            let mut fg = unsafe { graph.begin_slot(0, cmd) };
            let started = std::time::Instant::now();
            pool.begin_frame(&mut fg, allocator, bindless, *frame_number)
                .unwrap();
            self.cpu = started.elapsed();
            if let Some((id, base)) = read {
                let image = pool.image(id).unwrap();
                let out = fg.import_buffer(
                    "readback",
                    ImportedBuffer {
                        buffer: *readback,
                        size: all_levels_bytes(),
                        address: 0,
                        initial: BufferState::idle(),
                        final_state: None,
                    },
                );
                fg.add_pass("read back")
                    .write(out, Access::TransferWrite)
                    .execute(move |ctx| {
                        let range = vk::ImageSubresourceRange {
                            aspect_mask: vk::ImageAspectFlags::COLOR,
                            base_mip_level: 0,
                            level_count: LEVELS - base,
                            base_array_layer: 0,
                            layer_count: 1,
                        };
                        let barrier = |old, new, src, dst| {
                            vk::ImageMemoryBarrier2::default()
                                .src_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                                .src_access_mask(src)
                                .dst_stage_mask(vk::PipelineStageFlags2::ALL_COMMANDS)
                                .dst_access_mask(dst)
                                .old_layout(old)
                                .new_layout(new)
                                .src_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                                .dst_queue_family_index(vk::QUEUE_FAMILY_IGNORED)
                                .image(image)
                                .subresource_range(range)
                        };
                        let mut offset = 0;
                        let regions: Vec<_> = (base..LEVELS)
                            .map(|k| {
                                let region = vk::BufferImageCopy {
                                    buffer_offset: offset,
                                    image_subresource: vk::ImageSubresourceLayers {
                                        aspect_mask: vk::ImageAspectFlags::COLOR,
                                        mip_level: k - base,
                                        base_array_layer: 0,
                                        layer_count: 1,
                                    },
                                    image_extent: vk::Extent3D {
                                        width: level_side(k),
                                        height: level_side(k),
                                        depth: 1,
                                    },
                                    ..Default::default()
                                };
                                offset += u64::from(level_side(k).pow(2) * 4);
                                region
                            })
                            .collect();
                        // SAFETY: recording outside a rendering scope; every level of the
                        // image is uploaded and read-only between the pool's uploads.
                        unsafe {
                            ctx.device.cmd_pipeline_barrier2(
                                ctx.cmd,
                                &vk::DependencyInfo::default().image_memory_barriers(&[barrier(
                                    vk::ImageLayout::READ_ONLY_OPTIMAL,
                                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                                    vk::AccessFlags2::SHADER_SAMPLED_READ,
                                    vk::AccessFlags2::TRANSFER_READ,
                                )]),
                            );
                            ctx.device.cmd_copy_image_to_buffer(
                                ctx.cmd,
                                image,
                                vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                                ctx.buffer(out),
                                &regions,
                            );
                            ctx.device.cmd_pipeline_barrier2(
                                ctx.cmd,
                                &vk::DependencyInfo::default().image_memory_barriers(&[barrier(
                                    vk::ImageLayout::TRANSFER_SRC_OPTIMAL,
                                    vk::ImageLayout::READ_ONLY_OPTIMAL,
                                    vk::AccessFlags2::TRANSFER_READ,
                                    vk::AccessFlags2::SHADER_SAMPLED_READ,
                                )]),
                            );
                        }
                    });
            }
            fg.execute_with_bindless(allocator, Some(bindless)).unwrap();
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
        read.map(|(_, base)| {
            let ptr = readback_memory.as_ref().unwrap().mapped_ptr().unwrap();
            let bytes: u64 = (base..LEVELS)
                .map(|k| u64::from(level_side(k).pow(2) * 4))
                .sum();
            // SAFETY: the GPU is idle; the mapping covers every level.
            unsafe { core::slice::from_raw_parts(ptr.as_ptr(), bytes as usize) }.to_vec()
        })
    }

    fn finish(mut self) {
        // SAFETY: the device is idle.
        unsafe {
            self.graph
                .destroy(&mut self.allocator, Some(&self.bindless));
            self.pool.destroy(&mut self.allocator, &self.bindless);
            if let Some(memory) = self.readback_memory.take() {
                self.allocator.destroy_buffer(self.readback, memory);
            }
            self.device
                .raw()
                .destroy_command_pool(self.command_pool, None);
        }
        let Self {
            instance,
            device,
            allocator,
            bindless,
            ..
        } = self;
        drop(bindless);
        drop(allocator);
        drop(device);
        let report = instance.validation_report();
        println!(
            "validation (with synchronization validation): errors={} warnings={}",
            report.errors, report.warnings
        );
        assert_eq!(report.errors, 0, "{:#?}", report.first_errors);
    }
}

#[test]
fn levels_stream_in_and_the_texture_grows_from_its_tail() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let id = h
        .pool
        .add_empty(
            &mut h.allocator,
            SIZE,
            SIZE,
            TextureFormat::Rgba8Unorm,
            LEVELS,
        )
        .unwrap();
    assert_eq!((h.pool.index(id), h.pool.resident_level(id)), (None, None));

    // The tail: levels 3-5 (4², 2², 1²).
    let tail = h.filled(&packed(3, 3));
    h.pool.upload_levels(id, 3, 3, tail).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(3));
    let first_index = h.pool.index(id).unwrap();

    // Level 1 before level 2: uploaded, but not resident until level 2 is.
    let one = h.filled(&packed(1, 1));
    h.pool.upload_levels(id, 1, 1, one).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(3));
    assert_eq!(h.pool.index(id), Some(first_index));
    let two = h.filled(&packed(2, 1));
    h.pool.upload_levels(id, 2, 1, two).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(1));
    let second_index = h.pool.index(id).unwrap();
    assert_ne!(second_index, first_index);

    // Level 0 (4 KiB): the whole texture; its data is what was uploaded.
    let zero = h.filled(&packed(0, 1));
    h.pool.upload_levels(id, 0, 1, zero).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(0));
    let read = h.frame(Some(id)).unwrap();
    let expected: Vec<u8> = (0..LEVELS).flat_map(level).collect();
    assert_eq!(read, expected);

    // Levels outside the texture, or a stale texture: refused, the span given back.
    let bad = h.span(64).unwrap();
    assert!(matches!(
        h.pool.upload_levels(id, 5, 2, bad),
        Err(TextureError::BadLevels)
    ));
    h.pool.remove(id, h.frame_number, &h.bindless);
    let stale = h.span(64).unwrap();
    assert!(matches!(
        h.pool.upload_levels(id, 0, 1, stale),
        Err(TextureError::BadLevels)
    ));
    h.frame(None);
    h.finish();
}

/// A streamer can ask for a level again while its first upload still waits in the queue
/// for a frame's budget (it arrived from the drive, but is not in `uploaded` yet): each
/// level is copied into the image once. Copying it twice in one frame transitioned it
/// twice in one barrier batch (a validation error seen in `engine_streaming`'s budget
/// test, 2026-10-10); copying it again in a later frame would overwrite it while earlier
/// frames may still sample it.
#[test]
fn a_level_asked_for_again_is_uploaded_once() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let id = h
        .pool
        .add_empty(
            &mut h.allocator,
            SIZE,
            SIZE,
            TextureFormat::Rgba8Unorm,
            LEVELS,
        )
        .unwrap();

    // The same levels queued twice before a frame: the second is not queued.
    let tail = h.filled(&packed(3, 3));
    h.pool.upload_levels(id, 3, 3, tail).unwrap();
    assert_eq!(h.pool.info(id).unwrap().pending, 0b11_1000);
    let again = h.filled(&packed(3, 3));
    h.pool.upload_levels(id, 3, 3, again).unwrap();
    // Overlapping runs in one frame: level 2 then levels 1-2; each level copied once.
    let two = h.filled(&packed(2, 1));
    h.pool.upload_levels(id, 2, 1, two).unwrap();
    let one_two = h.filled(&packed(1, 2));
    h.pool.upload_levels(id, 1, 2, one_two).unwrap();
    h.frame(None);
    let info = h.pool.info(id).unwrap();
    assert_eq!((info.uploaded, info.pending), (0b11_1110, 0));
    assert_eq!(h.pool.resident_level(id), Some(1));

    // A run over a level the image has: only the missing one is copied.
    let zero_one = h.filled(&packed(0, 2));
    h.pool.upload_levels(id, 0, 2, zero_one).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(0));
    let read = h.frame(Some(id)).unwrap();
    let expected: Vec<u8> = (0..LEVELS).flat_map(level).collect();
    assert_eq!(read, expected);
    h.finish();
}

/// A texture reallocated before any of its levels reached its image (they wait in the
/// queue for a frame's budget) has nothing to copy into the new image: the reallocation
/// recorded a copy of no regions, which is invalid (seen in the golden test bed's
/// tight-budget shot, 2026-10-10). Its queued levels still arrive, in the new image.
#[test]
fn a_texture_reallocated_before_its_levels_arrive_copies_nothing() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    // Two textures whose images hold levels 3-5 to start. The first has its tail uploaded;
    // the second's waits in the queue.
    let add = |h: &mut Harness| {
        h.pool
            .add_streamed(
                &mut h.allocator,
                SIZE,
                SIZE,
                TextureFormat::Rgba8Unorm,
                LEVELS,
                3,
            )
            .unwrap()
    };
    let (other, id) = (add(&mut h), add(&mut h));
    let other_tail = h.filled(&packed(3, 3));
    h.pool.upload_levels(other, 3, 3, other_tail).unwrap();
    h.frame(None);
    let tail = h.filled(&packed(3, 3));
    h.pool.upload_levels(id, 3, 3, tail).unwrap();
    // Both make room for level 2 in the same frame: one copies its levels into its new
    // image, the other has none there yet.
    h.pool.set_base(other, 2).unwrap();
    h.pool.set_base(id, 2).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(other), Some(3));
    let info = h.pool.info(id).unwrap();
    assert_eq!((info.base, info.uploaded, info.pending), (2, 0b11_1000, 0));
    assert_eq!(h.pool.resident_level(id), Some(3));
    // Level 2 after it: the image holds the data as uploaded.
    let two = h.filled(&packed(2, 1));
    h.pool.upload_levels(id, 2, 1, two).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(2));
    let read = h.frame_from(Some((id, 2))).unwrap();
    let expected: Vec<u8> = (2..LEVELS).flat_map(level).collect();
    assert_eq!(read, expected);
    h.finish();
}

#[test]
fn the_staging_ring_is_reused_once_its_copies_are_done() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 4 * STAGING_ALIGN);
    assert!(matches!(
        h.pool.staging(&mut h.allocator, 5 * STAGING_ALIGN),
        Err(TextureError::StagingTooSmall)
    ));
    let id = h
        .pool
        .add_empty(
            &mut h.allocator,
            SIZE,
            SIZE,
            TextureFormat::Rgba8Unorm,
            LEVELS,
        )
        .unwrap();
    // Level 0 is exactly one block; four fill the ring.
    let spans: Vec<StagingSpan> = (0..4).map(|_| h.filled(&packed(0, 1))).collect();
    assert!(h.span(1).is_none());
    // A span given back without an upload frees its memory once the older ones are back.
    let mut spans = spans.into_iter();
    let first = spans.next().unwrap();
    h.pool.upload_levels(id, 0, 1, first).unwrap();
    for span in spans {
        h.pool.cancel_staging(span);
    }
    assert!(
        h.span(1).is_none(),
        "the upload's span is still being copied"
    );
    h.frame(None);
    // The frame that copied it has not been collected yet (it is, at the next frame).
    h.frame(None);
    let again = h.span(4 * STAGING_ALIGN);
    assert!(again.is_some());
    h.pool.cancel_staging(again.unwrap());
    h.finish();
}

#[test]
fn residency_grows_and_shrinks_by_copying_into_images_of_another_size() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    // The image holds levels 3-5 only.
    let id = h
        .pool
        .add_streamed(
            &mut h.allocator,
            SIZE,
            SIZE,
            TextureFormat::Rgba8Unorm,
            LEVELS,
            3,
        )
        .unwrap();
    // Levels below the image's first are refused.
    let early = h.filled(&packed(1, 1));
    assert!(matches!(
        h.pool.upload_levels(id, 1, 1, early),
        Err(TextureError::BadLevels)
    ));
    let tail = h.filled(&packed(3, 3));
    h.pool.upload_levels(id, 3, 3, tail).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(3));
    let small = h.pool.info(id).unwrap().bytes;
    let tail_index = h.pool.index(id).unwrap();

    // Grow to level 1: a new image; the tail is copied over and stays resident (with a new
    // view and index); levels 1 and 2 arrive into it.
    h.pool.set_base(id, 1).unwrap();
    assert_eq!(h.pool.info(id).unwrap().planned_base, 1);
    let one_two = h.filled(&packed(1, 2));
    h.pool.upload_levels(id, 1, 2, one_two).unwrap();
    h.frame(None);
    let info = h.pool.info(id).unwrap();
    assert_eq!((info.base, info.resident), (1, 1));
    assert!(info.bytes > small);
    assert_ne!(h.pool.index(id), Some(tail_index));
    assert!(h.pool.moved_bytes() > 0);
    // Both images exist until the frames that used the old one have finished.
    let (live, retiring) = h.pool.memory();
    assert_eq!(live, info.bytes);
    assert_eq!(retiring, small);
    let read = h.frame_from(Some((id, 1))).unwrap();
    let expected: Vec<u8> = (1..LEVELS).flat_map(level).collect();
    assert_eq!(read, expected);
    h.frame(None);
    assert_eq!(h.pool.memory().1, 0, "the old image is freed");

    // Shrink to level 4: the finest levels are evicted, their memory returned; the rest
    // is what was uploaded.
    h.pool.set_base(id, 4).unwrap();
    h.frame(None);
    let info = h.pool.info(id).unwrap();
    assert_eq!((info.base, info.resident), (4, 4));
    assert!(info.bytes < small);
    let read = h.frame_from(Some((id, 4))).unwrap();
    let expected: Vec<u8> = (4..LEVELS).flat_map(level).collect();
    assert_eq!(read, expected);
    let gone = h.filled(&packed(2, 1));
    assert!(matches!(
        h.pool.upload_levels(id, 2, 1, gone),
        Err(TextureError::BadLevels)
    ));

    // An upload queued before an eviction that drops its level is not made.
    h.pool.set_base(id, 0).unwrap();
    let zero_to_three = h.filled(&packed(0, 4));
    h.pool.upload_levels(id, 0, 4, zero_to_three).unwrap();
    h.pool.set_base(id, 2).unwrap();
    h.frame(None);
    let info = h.pool.info(id).unwrap();
    assert_eq!((info.base, info.resident), (2, 4));
    assert_eq!(h.pool.pending(), (0, 0));
    h.frame(None);
    h.frame(None);
    h.finish();
}

#[test]
fn reallocations_share_the_frame_budget_with_uploads() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let ids: Vec<TextureId> = (0..3)
        .map(|_| {
            h.pool
                .add_streamed(
                    &mut h.allocator,
                    SIZE,
                    SIZE,
                    TextureFormat::Rgba8Unorm,
                    LEVELS,
                    1,
                )
                .unwrap()
        })
        .collect();
    for &id in &ids {
        let levels = h.filled(&packed(1, 5));
        h.pool.upload_levels(id, 1, 5, levels).unwrap();
    }
    h.frame(None);
    // Moving a texture to level 0 copies levels 1-5 (1,364 bytes); with a budget of
    // 2,000 bytes a frame makes one move.
    h.pool.set_frame_budget(2000);
    for &id in &ids {
        h.pool.set_base(id, 0).unwrap();
    }
    for frame in 1..=3 {
        h.frame(None);
        assert_eq!(h.pool.pending_moves(), 3 - frame);
        assert!(h.pool.last_frame_bytes() <= 2000);
    }
    assert!(ids.iter().all(|&id| h.pool.info(id).unwrap().base == 0));
    h.frame(None);
    h.finish();
}

/// A level that joins a texture already shown fades in (ADR 0078): the view starts at the
/// level shown and moves a quarter of a level finer at each step, with a new bindless index
/// each time, until it reaches the new level. With fades off, a level shows at once.
#[test]
fn a_new_level_fades_in_a_quarter_level_at_a_time() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let fades = device.image_view_min_lod();
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    // Four frames a level: a step each frame.
    h.pool.set_mip_fade(Some(MipFade::Frames(4)));
    let id = h
        .pool
        .add_empty(
            &mut h.allocator,
            SIZE,
            SIZE,
            TextureFormat::Rgba8Unorm,
            LEVELS,
        )
        .unwrap();
    let tail = h.filled(&packed(3, 3));
    h.pool.upload_levels(id, 3, 3, tail).unwrap();
    h.frame(None);
    // The first levels show at once: nothing was shown before them.
    assert_eq!(h.pool.shown_level(id), Some(3.0));
    assert_eq!(h.pool.fading(), 0);
    let two = h.filled(&packed(2, 1));
    h.pool.upload_levels(id, 2, 1, two).unwrap();
    h.frame(None);
    assert_eq!(h.pool.resident_level(id), Some(2));
    if !fades {
        println!("no VK_EXT_image_view_min_lod: levels show at once");
        assert_eq!(h.pool.shown_level(id), Some(2.0));
        h.finish();
        return;
    }
    // Arrived this frame: still shown from level 3, then a quarter of a level a frame.
    let mut shown = vec![h.pool.shown_level(id).unwrap()];
    let mut indices = vec![h.pool.index(id).unwrap()];
    for _ in 0..5 {
        h.frame(None);
        shown.push(h.pool.shown_level(id).unwrap());
        indices.push(h.pool.index(id).unwrap());
    }
    assert_eq!(shown, [3.0, 2.75, 2.5, 2.25, 2.0, 2.0]);
    assert!(
        indices.windows(2).take(4).all(|w| w[0] != w[1]),
        "{indices:?}"
    );
    assert_eq!(indices[4], indices[5]);
    assert_eq!(h.pool.fading(), 0);
    // Turned off: the next level shows at once.
    h.pool.set_mip_fade(None);
    let one = h.filled(&packed(1, 1));
    h.pool.upload_levels(id, 1, 1, one).unwrap();
    h.frame(None);
    assert_eq!(h.pool.shown_level(id), Some(1.0));
    h.finish();
}

fn two_growing_textures(h: &mut Harness) -> [TextureId; 2] {
    let ids = std::array::from_fn(|_| {
        h.pool
            .add_streamed(
                &mut h.allocator,
                SIZE,
                SIZE,
                TextureFormat::Rgba8Unorm,
                LEVELS,
                1,
            )
            .unwrap()
    });
    for id in ids {
        let span = h.filled(&packed(1, 5));
        h.pool.upload_levels(id, 1, 5, span).unwrap();
    }
    h.frame(None);
    h.frame(None);
    for id in ids {
        h.pool.set_base(id, 0).unwrap();
    }
    ids
}

#[test]
fn an_upload_waits_for_the_growth_that_makes_room_for_it() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let [first, second] = two_growing_textures(&mut h);
    let level_zero = h.filled(&packed(0, 1));
    h.pool.upload_levels(second, 0, 1, level_zero).unwrap();
    h.pool.set_frame_budget(2000);
    // One 1,364 byte copy fits. The upload for the second texture is
    // valid for its planned base, although its current image starts at 1.
    h.frame(None);
    assert_eq!(h.pool.info(first).unwrap().base, 0);
    assert_eq!(h.pool.info(second).unwrap().base, 1);
    assert_eq!(h.pool.pending(), (1, 4096));
    assert_eq!(h.pool.info(second).unwrap().pending, 1);
    h.frame(None);
    assert_eq!(h.pool.info(second).unwrap().base, 0);
    assert_eq!(h.pool.pending(), (1, 4096));
    let bytes = h.frame(Some(second)).unwrap();
    assert_eq!(bytes, (0..LEVELS).flat_map(level).collect::<Vec<_>>());
    assert_eq!(h.pool.pending(), (0, 0));
    h.finish();
}

impl Harness {
    // All previous submissions were waited for. End this recording without
    // submitting any work, exactly as callers do when begin_frame fails.
    fn fail_frame(&mut self, point: super::Fault) {
        let d = self.device.raw();
        // SAFETY: this command buffer is idle and its pool permits resets.
        unsafe {
            d.reset_command_buffer(self.cmd, vk::CommandBufferResetFlags::empty())
                .unwrap();
            d.begin_command_buffer(self.cmd, &vk::CommandBufferBeginInfo::default())
                .unwrap();
        }
        self.frame_number += 1;
        self.pool.fail = Some(point);
        {
            // SAFETY: no frame is in flight.
            let mut fg = unsafe { self.graph.begin_slot(0, self.cmd) };
            let err = self
                .pool
                .begin_frame(
                    &mut fg,
                    &mut self.allocator,
                    &self.bindless,
                    self.frame_number,
                )
                .unwrap_err();
            assert!(matches!(
                err,
                engine_rhi::RhiError::Vulkan {
                    result: vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
                    ..
                }
            ));
        }
        self.pool.fail = None;
        // SAFETY: recording ended without entering a render pass.
        unsafe { d.end_command_buffer(self.cmd).unwrap() };
    }

    fn allocated_bytes(&self) -> u64 {
        self.allocator
            .heap_stats()
            .iter()
            .map(|heap| heap.allocated_bytes + heap.dedicated_bytes)
            .sum()
    }
}

#[test]
fn failed_batch_keeps_the_old_views_and_retries_the_original_requests() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let [a, b] = two_growing_textures(&mut h);
    // Mix a ring upload with an owned upload. Both must survive a failed frame.
    for id in [a, b] {
        let span = h.filled(&packed(0, 1));
        h.pool.upload_levels(id, 0, 1, span).unwrap();
    }
    let owned = h
        .pool
        .add(
            &h.device,
            &mut h.allocator,
            super::TextureLevels {
                width: SIZE,
                height: SIZE,
                format: TextureFormat::Rgba8Unorm,
                levels: (0..LEVELS).map(level).collect(),
            },
        )
        .unwrap();
    let snapshot = |h: &Harness| {
        (
            [a, b, owned].map(|id| (h.pool.info(id), h.pool.image(id), h.pool.index(id))),
            h.pool.pending_moves(),
            h.pool.pending(),
            h.pool.generation(),
            h.pool.memory(),
            h.pool.moved_bytes(),
            h.pool.uploaded_bytes(),
            h.allocated_bytes(),
        )
    };
    let before = snapshot(&h);
    for failure in [
        super::Fault::Image(b),
        super::Fault::Staging,
        super::Fault::View(b),
        super::Fault::View(owned),
    ] {
        h.fail_frame(failure);
        assert_eq!(snapshot(&h), before, "{failure:?}");
        assert_eq!(h.pool.last_frame_bytes(), 0);
    }
    // No set_base or upload is reissued. One healthy frame must recover all
    // levels, including the coarse levels copied from the original images.
    let expected = (0..LEVELS).flat_map(level).collect::<Vec<_>>();
    for id in [a, b, owned] {
        let data = h.frame(Some(id)).unwrap();
        assert_eq!(data, expected);
        assert_eq!(h.pool.resident_level(id), Some(0));
        assert_eq!(h.pool.info(id).unwrap().pending, 0);
    }
    assert_eq!(h.pool.pending_moves(), 0);
    assert_eq!(h.pool.pending(), (0, 0));
    assert_eq!(h.pool.moved_bytes(), 2 * 1364);
    h.finish();
}

#[test]
#[ignore = "manual CPU timings of TexturePool::begin_frame without validation"]
fn time_texture_migrations() {
    let Some((instance, device)) = gpu_with_validation(false) else {
        return;
    };
    let n = 64;
    let mut h = Harness::new(instance, device, (n + 1) * STAGING_ALIGN);
    let ids: Vec<_> = (0..n)
        .map(|_| {
            h.pool
                .add_streamed(
                    &mut h.allocator,
                    SIZE,
                    SIZE,
                    TextureFormat::Rgba8Unorm,
                    LEVELS,
                    1,
                )
                .unwrap()
        })
        .collect();
    for &id in &ids {
        let span = h.filled(&packed(1, 5));
        h.pool.upload_levels(id, 1, 5, span).unwrap();
    }
    h.frame(None);
    let mut elapsed = Vec::new();
    let mut idle = Vec::new();
    for i in 0..220 {
        for &id in &ids {
            h.pool.set_base(id, i % 2).unwrap();
        }
        h.bindless.collect(h.frame_number);
        h.frame(None);
        assert!(ids.iter().all(|&id| h.pool.index(id).is_some()));
        if i >= 20 {
            elapsed.push(h.cpu);
        }
    }
    for i in 0..220 {
        h.frame(None);
        if i >= 20 {
            idle.push(h.cpu);
        }
    }
    elapsed.sort_unstable();
    idle.sort_unstable();
    println!(
        "{n} replacements 32x32, 200 samples, median {:?}, p95 {:?}, idle median {:?}, PoolTexture {} bytes",
        elapsed[100],
        elapsed[190],
        idle[100],
        core::mem::size_of::<super::PoolTexture>()
    );
    h.finish();
}

#[test]
fn a_failed_batch_can_be_cancelled_retargeted_or_removed() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let [a, b] = two_growing_textures(&mut h);
    for id in [a, b] {
        let span = h.filled(&packed(0, 1));
        h.pool.upload_levels(id, 0, 1, span).unwrap();
    }
    h.fail_frame(super::Fault::View(b));
    // The first id now occurs twice in the move queue. The second's slot
    // will be reused before the next upload. Neither can be copied twice.
    h.pool.set_base(a, 1).unwrap();
    h.pool.set_base(a, 0).unwrap();
    h.pool.remove(b, h.frame_number, &h.bindless);
    let next = h
        .pool
        .add_empty(
            &mut h.allocator,
            SIZE,
            SIZE,
            TextureFormat::Rgba8Unorm,
            LEVELS,
        )
        .unwrap();
    assert_eq!(next.slot(), b.slot());
    assert_ne!(next, b);
    let span = h.filled(&packed(0, LEVELS));
    h.pool.upload_levels(next, 0, LEVELS, span).unwrap();
    let expected = (0..LEVELS).flat_map(level).collect::<Vec<_>>();
    assert_eq!(h.frame(Some(a)).unwrap(), expected);
    assert_eq!(h.pool.moved_bytes(), 1364);
    assert!(h.pool.info(b).is_none());
    assert_eq!(h.frame(Some(next)).unwrap(), expected);
    assert_eq!(h.pool.pending_moves(), 0);
    assert_eq!(h.pool.pending(), (0, 0));
    // The failed frame and the discarded upload returned all ring spans.
    let all = h.span(16 * STAGING_ALIGN).unwrap();
    h.pool.cancel_staging(all);
    h.finish();
}

#[test]
fn a_failed_fade_keeps_the_old_lod_and_exposes_earlier_view_changes() {
    let Some((instance, device)) = gpu() else {
        return;
    };
    if !device.image_view_min_lod() {
        return;
    }
    let mut h = Harness::new(instance, device, 16 * STAGING_ALIGN);
    let [a, b] = two_growing_textures(&mut h);
    h.pool.set_mip_fade(Some(MipFade::Frames(4)));
    for id in [a, b] {
        let span = h.filled(&packed(0, 1));
        h.pool.upload_levels(id, 0, 1, span).unwrap();
    }
    h.frame(None);
    let [ia, ib] = [a, b].map(|id| h.pool.index(id).unwrap());
    let generation = h.pool.generation();
    h.fail_frame(super::Fault::View(b));
    assert_ne!(h.pool.index(a), Some(ia));
    assert_eq!(h.pool.index(b), Some(ib));
    assert_eq!(h.pool.generation(), generation + 1);
    assert_eq!(h.pool.last_frame_bytes(), 0);
    assert_eq!(h.pool.shown_level(a), Some(0.75));
    assert_eq!(h.pool.shown_level(b), Some(1.));
    h.frame(None);
    assert_ne!(h.pool.index(b), Some(ib));
    assert_eq!(h.pool.shown_level(b), Some(0.75));
    h.finish();
}
