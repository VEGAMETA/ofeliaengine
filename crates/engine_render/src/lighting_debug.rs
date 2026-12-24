//! Per-viewport GPU lighting diagnostic views (E14.4, ADR 0073, ADR 0088).
//!
//! Separate debug passes and Slang entry points (`shaders/lighting_debug.slang`) that read
//! existing GPU buffers and atlases directly with zero CPU readback. When [`LightingDebugMode::Lit`]
//! (the default) is active, `LightingDebugPipelines` is never created and zero passes,
//! resources, or shader register pressure are added.

use crate::gi::{GiFrame, GiVolumeData};
use crate::graph::{Access, FrameGraph, LoadOp, ShaderStages, StoreOp, Texture};
use crate::upload::UploadRing;
use engine_core::math::{Mat4, Vec3};
use engine_rhi::ash::vk;
use engine_rhi::{
    Bindless, Blend, Device, GraphicsPipelineDesc, Pipeline, PipelineDesc, RhiError,
    ShaderStageDesc, spirv_words,
};

const FULLSCREEN_VERTEX: &[u8] =
    include_bytes!("../shaders/lighting_debug.debugFullscreenVertex.spv");
const INDIRECT_GI_FRAGMENT: &[u8] =
    include_bytes!("../shaders/lighting_debug.debugIndirectGiFragment.spv");
const REFLECTIONS_FRAGMENT: &[u8] =
    include_bytes!("../shaders/lighting_debug.debugReflectionsFragment.spv");
const PROBE_VERTEX: &[u8] = include_bytes!("../shaders/lighting_debug.debugProbeVertex.spv");
const PROBE_IRRADIANCE_FRAGMENT: &[u8] =
    include_bytes!("../shaders/lighting_debug.debugProbeIrradianceFragment.spv");
const PROBE_STATUS_FRAGMENT: &[u8] =
    include_bytes!("../shaders/lighting_debug.debugProbeStatusFragment.spv");

/// Matches `SPHERE_SLICES * SPHERE_STACKS * 6` in `lighting_debug.slang`.
const SPHERE_VERTICES: u32 = 12 * 6 * 6;

/// Flag bits in `ReflectDebugPush::flags` (`lighting_debug.slang`).
pub(crate) const REFLECT_FLAG_PROBES: u32 = 1 << 0;
pub(crate) const REFLECT_FLAG_SSR: u32 = 1 << 1;
pub(crate) const REFLECT_FLAG_ENV: u32 = 1 << 2;

/// Per-viewport GPU lighting visualization mode (ADR 0073, ADR 0088).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LightingDebugMode {
    /// Normal lit rendering (default — zero extra passes, resources, or shader registers).
    #[default]
    Lit,
    /// Direct sun and local lights only (no indirect GI, sky ambient/IBL, or reflections).
    DirectLighting,
    /// Pure probe GI diffuse irradiance separated from the sky fallback.
    IndirectGi,
    /// Specular reflections (SSR over reflection probes over sky environment).
    Reflections,
    /// Lit scene with instanced probe spheres colored by the live GPU irradiance atlas.
    GiProbes,
    /// Lit scene with instanced probe spheres colored by GPU state: active (green),
    /// relocated (amber), disabled (red).
    ProbeStatus,
}

impl LightingDebugMode {
    /// Whether this mode is a non-default diagnostic visualization.
    pub const fn is_debug(self) -> bool {
        !matches!(self, Self::Lit)
    }

    /// Whether this mode requires [`LightingDebugPipelines`] on the GPU.
    pub(crate) const fn needs_pipelines(self) -> bool {
        matches!(
            self,
            Self::IndirectGi | Self::Reflections | Self::GiProbes | Self::ProbeStatus
        )
    }
}

/// `GiDebugFrame` in `lighting_debug.slang` (192 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct GiDebugFrame {
    volume: GiVolumeData,
    world_from_clip: [f32; 16],
    eye: [f32; 4],
    ndc_per_pixel: [f32; 2],
    size: [u32; 2],
}

/// `GiDebugPush` in `lighting_debug.slang` (24 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct GiDebugPush {
    frame: u64,
    probes: u64,
    depth: u32,
    _pad: u32,
}

/// `ReflectDebugPush` in `lighting_debug.slang` (32 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct ReflectDebugPush {
    frame: u64,
    depth: u32,
    nr: u32,
    weight: u32,
    ssr: u32,
    flags: u32,
    _pad: u32,
}

/// `ProbeSphereFrame` in `lighting_debug.slang` (160 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct ProbeSphereFrame {
    volume: GiVolumeData,
    clip_from_world: [f32; 16],
}

/// `ProbeSpherePush` in `lighting_debug.slang` (24 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct ProbeSpherePush {
    frame: u64,
    probes: u64,
    status_mode: u32,
    _pad: u32,
}

const _: () = assert!(size_of::<GiDebugFrame>() == 192);
const _: () = assert!(size_of::<GiDebugPush>() == 24);
const _: () = assert!(size_of::<ReflectDebugPush>() == 32);
const _: () = assert!(size_of::<ProbeSphereFrame>() == 160);
const _: () = assert!(size_of::<ProbeSpherePush>() == 24);

/// Lazily created pipelines for GPU lighting diagnostic views.
#[derive(Debug)]
pub(crate) struct LightingDebugPipelines {
    indirect_gi: Pipeline,
    reflections: Pipeline,
    probe_irradiance: Pipeline,
    probe_status: Pipeline,
}

impl LightingDebugPipelines {
    /// Creates all four lighting debug graphics pipelines in one batch.
    pub(crate) fn new(
        device: &Device,
        bindless: &Bindless,
        color_format: vk::Format,
        depth_format: vk::Format,
    ) -> Result<Self, RhiError> {
        let invalid = || RhiError::Vulkan {
            call: "embedded lighting debug SPIR-V",
            result: vk::Result::ERROR_INVALID_SHADER_NV,
        };
        let fullscreen_vs = spirv_words(FULLSCREEN_VERTEX).ok_or_else(invalid)?;
        let indirect_gi_fs = spirv_words(INDIRECT_GI_FRAGMENT).ok_or_else(invalid)?;
        let reflections_fs = spirv_words(REFLECTIONS_FRAGMENT).ok_or_else(invalid)?;
        let probe_vs = spirv_words(PROBE_VERTEX).ok_or_else(invalid)?;
        let probe_irradiance_fs = spirv_words(PROBE_IRRADIANCE_FRAGMENT).ok_or_else(invalid)?;
        let probe_status_fs = spirv_words(PROBE_STATUS_FRAGMENT).ok_or_else(invalid)?;

        let color_formats = [color_format];
        let fullscreen = |fragment, entry| {
            PipelineDesc::Graphics(GraphicsPipelineDesc {
                color_formats: &color_formats,
                cull_mode: vk::CullModeFlags::NONE,
                depth_test: false,
                depth_write: false,
                blend: Blend::Opaque,
                ..GraphicsPipelineDesc::new(
                    ShaderStageDesc {
                        spirv: &fullscreen_vs,
                        entry: c"debugFullscreenVertex",
                    },
                    Some(ShaderStageDesc {
                        spirv: fragment,
                        entry,
                    }),
                )
            })
        };
        let spheres = |fragment, entry| {
            PipelineDesc::Graphics(GraphicsPipelineDesc {
                color_formats: &color_formats,
                depth_format,
                cull_mode: vk::CullModeFlags::NONE,
                depth_test: true,
                depth_write: true,
                depth_compare: vk::CompareOp::LESS_OR_EQUAL,
                blend: Blend::Opaque,
                ..GraphicsPipelineDesc::new(
                    ShaderStageDesc {
                        spirv: &probe_vs,
                        entry: c"debugProbeVertex",
                    },
                    Some(ShaderStageDesc {
                        spirv: fragment,
                        entry,
                    }),
                )
            })
        };

        let descs = [
            fullscreen(&indirect_gi_fs, c"debugIndirectGiFragment"),
            fullscreen(&reflections_fs, c"debugReflectionsFragment"),
            spheres(&probe_irradiance_fs, c"debugProbeIrradianceFragment"),
            spheres(&probe_status_fs, c"debugProbeStatusFragment"),
        ];
        let mut pipelines =
            Pipeline::create_many(device, bindless.pipeline_layout(), &descs)?.into_iter();
        let mut next = || {
            pipelines.next().ok_or(RhiError::Vulkan {
                call: "lighting debug pipelines (fewer than described)",
                result: vk::Result::ERROR_UNKNOWN,
            })
        };
        Ok(Self {
            indirect_gi: next()?,
            reflections: next()?,
            probe_irradiance: next()?,
            probe_status: next()?,
        })
    }

    /// Declares the pure probe-GI irradiance pass (no sky fallback) into `color`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_indirect_gi_pass<'g>(
        &'g self,
        fg: &mut FrameGraph<'g>,
        ring: &mut UploadRing,
        bindless: &'g Bindless,
        volume: GiFrame<'g>,
        color: Texture,
        depth: Texture,
        size: [u32; 2],
        clip_from_world: Mat4,
        eye: Vec3,
    ) -> Option<()> {
        let frame = GiDebugFrame {
            volume: volume.volume_data(),
            world_from_clip: clip_from_world.inverse().to_cols_array(),
            eye: [eye.x, eye.y, eye.z, 0.0],
            ndc_per_pixel: [2.0 / size[0].max(1) as f32, 2.0 / size[1].max(1) as f32],
            size,
        };
        let frame_address = ring.push(&[frame])?;
        let pipeline = &self.indirect_gi;
        let probes = volume.probes;
        fg.add_pass("lighting debug indirect gi")
            .color(color, LoadOp::DontCare, StoreOp::Store)
            .read(depth, Access::Sampled(ShaderStages::FRAGMENT))
            .read(volume.irradiance, Access::Sampled(ShaderStages::FRAGMENT))
            .read(volume.moments, Access::Sampled(ShaderStages::FRAGMENT))
            .read(probes, Access::StorageRead(ShaderStages::FRAGMENT))
            .execute(move |ctx| {
                let Some(depth_index) = ctx.sampled_index(depth) else {
                    return;
                };
                let push = GiDebugPush {
                    frame: frame_address,
                    probes: ctx.address(probes),
                    depth: depth_index,
                    _pad: 0,
                };
                let area = ctx.render_area();
                // SAFETY: recording inside the pass's rendering scope; constants live in
                // the upload ring and all read resources are declared on the pass.
                unsafe {
                    pipeline.bind(ctx.cmd);
                    bindless.bind(ctx.cmd, vk::PipelineBindPoint::GRAPHICS);
                    set_viewport_scissor(ctx.device, ctx.cmd, area);
                    bindless.push_constants(ctx.cmd, bytemuck::bytes_of(&push));
                    ctx.device.cmd_draw(ctx.cmd, 3, 1, 0, 0);
                }
            });
        Some(())
    }

    /// Declares the specular reflections diagnostic pass, overwriting `color` with
    /// `weight * reflection` (SSR over probes over sky environment; black on sky pixels).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_reflections_pass<'g>(
        &'g self,
        fg: &mut FrameGraph<'g>,
        bindless: &'g Bindless,
        frame_address: u64,
        color: Texture,
        depth: Texture,
        nr: Texture,
        weight: Texture,
        env_prefiltered: Option<Texture>,
        probes_array: Option<Texture>,
        ssr: Option<Texture>,
        flags: u32,
    ) {
        let pipeline = &self.reflections;
        let mut pass = fg
            .add_pass("lighting debug reflections")
            .color(color, LoadOp::DontCare, StoreOp::Store)
            .read(depth, Access::Sampled(ShaderStages::FRAGMENT))
            .read(nr, Access::Sampled(ShaderStages::FRAGMENT))
            .read(weight, Access::Sampled(ShaderStages::FRAGMENT));
        if let Some(env) = env_prefiltered {
            pass = pass.read(env, Access::Sampled(ShaderStages::FRAGMENT));
        }
        if let Some(probes) = probes_array {
            pass = pass.read(probes, Access::Sampled(ShaderStages::FRAGMENT));
        }
        if let Some(ssr_tex) = ssr {
            pass = pass.read(ssr_tex, Access::Sampled(ShaderStages::FRAGMENT));
        }
        pass.execute(move |ctx| {
            let (Some(depth_idx), Some(nr_idx), Some(weight_idx)) = (
                ctx.sampled_index(depth),
                ctx.sampled_index(nr),
                ctx.sampled_index(weight),
            ) else {
                return;
            };
            let ssr_idx = ssr.and_then(|t| ctx.sampled_index(t)).unwrap_or(0);
            let push = ReflectDebugPush {
                frame: frame_address,
                depth: depth_idx,
                nr: nr_idx,
                weight: weight_idx,
                ssr: ssr_idx,
                flags,
                _pad: 0,
            };
            let area = ctx.render_area();
            // SAFETY: recording inside the pass's rendering scope; constants live in the
            // upload ring and all read resources are declared on the pass.
            unsafe {
                pipeline.bind(ctx.cmd);
                bindless.bind(ctx.cmd, vk::PipelineBindPoint::GRAPHICS);
                set_viewport_scissor(ctx.device, ctx.cmd, area);
                bindless.push_constants(ctx.cmd, bytemuck::bytes_of(&push));
                ctx.device.cmd_draw(ctx.cmd, 3, 1, 0, 0);
            }
        });
    }

    /// Declares the instanced probe spheres pass over the lit scene (`status_mode = false`
    /// samples the live GPU octahedral irradiance atlas; `status_mode = true` colors by
    /// active/relocated/disabled GPU probe state). Zero CPU readback.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_probe_spheres_pass<'g>(
        &'g self,
        fg: &mut FrameGraph<'g>,
        ring: &mut UploadRing,
        bindless: &'g Bindless,
        volume: GiFrame<'g>,
        color: Texture,
        depth: Texture,
        clip_from_world: Mat4,
        status_mode: bool,
    ) -> Option<()> {
        let count = volume.probe_count();
        if count == 0 {
            return Some(());
        }
        let frame = ProbeSphereFrame {
            volume: volume.volume_data(),
            clip_from_world: clip_from_world.to_cols_array(),
        };
        let frame_address = ring.push(&[frame])?;
        let pipeline = if status_mode {
            &self.probe_status
        } else {
            &self.probe_irradiance
        };
        let probes = volume.probes;
        let name = if status_mode {
            "lighting debug probe status"
        } else {
            "lighting debug gi probes"
        };
        let mut pass = fg
            .add_pass(name)
            .color(color, LoadOp::Load, StoreOp::Store)
            .depth(depth, LoadOp::Load, StoreOp::Store)
            .read(probes, Access::StorageRead(ShaderStages::VERTEX));
        if !status_mode {
            pass = pass.read(volume.irradiance, Access::Sampled(ShaderStages::FRAGMENT));
        }
        pass.execute(move |ctx| {
            let push = ProbeSpherePush {
                frame: frame_address,
                probes: ctx.address(probes),
                status_mode: u32::from(status_mode),
                _pad: 0,
            };
            let area = ctx.render_area();
            // SAFETY: recording inside the pass's rendering scope; procedural sphere
            // vertices require no vertex buffer, and probe buffers are read-declared.
            unsafe {
                pipeline.bind(ctx.cmd);
                bindless.bind(ctx.cmd, vk::PipelineBindPoint::GRAPHICS);
                set_viewport_scissor(ctx.device, ctx.cmd, area);
                bindless.push_constants(ctx.cmd, bytemuck::bytes_of(&push));
                ctx.device.cmd_draw(ctx.cmd, SPHERE_VERTICES, count, 0, 0);
            }
        });
        Some(())
    }
}

/// # Safety
///
/// `cmd` is currently recording inside a dynamic rendering scope.
unsafe fn set_viewport_scissor(
    device: &engine_rhi::ash::Device,
    cmd: vk::CommandBuffer,
    area: vk::Rect2D,
) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        device.cmd_set_viewport(
            cmd,
            0,
            &[vk::Viewport {
                x: area.offset.x as f32,
                y: area.offset.y as f32,
                width: area.extent.width as f32,
                height: area.extent.height as f32,
                min_depth: 0.0,
                max_depth: 1.0,
            }],
        );
        device.cmd_set_scissor(cmd, 0, &[area]);
    }
}
