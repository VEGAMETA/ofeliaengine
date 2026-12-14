//! Light pipelines are requested only for a lit 2D view. No new shader work
//! enters the existing sprite, UI, multiply or depth-tested pipelines.

use crate::Render2dError;
use crate::lighting::{PreparedLights, STRIP};
use core::ffi::CStr;
use engine_render::graph::{Access, FrameGraph, ShaderStages, Texture, TextureDesc};
use engine_rhi::ash::vk;
use engine_rhi::{
    Bindless, Blend, Device, GraphicsPipelineDesc, LazyPipeline, Pipeline, PipelineDesc, RhiError,
    ShaderStageDesc, spirv_words,
};

const DIRECT: &[u8] = include_bytes!("../shaders/lighting.fragmentLit.spv");
const TEXTURE: &[u8] = include_bytes!("../shaders/lighting.fragmentLightTexture.spv");
const TEXTURE_FLAT: &[u8] = include_bytes!("../shaders/lighting.fragmentLightTextureFlat.spv");
const SHADOW: &[u8] = include_bytes!("../shaders/shadow2d.shadowStrips.spv");
const BAKE: &[u8] = include_bytes!("../shaders/lighting.lightTexture.spv");

pub(crate) struct LightPipelines {
    direct: LazyPipeline,
    texture: LazyPipeline,
    texture_flat: LazyPipeline,
    shadow: LazyPipeline,
    bake: LazyPipeline,
    pub(crate) max_rows: u32,
}

#[derive(Clone, Copy)]
#[repr(C)]
pub(crate) struct LightInputs {
    pub(crate) frame: u64,
    pub(crate) strips: u32,
    pub(crate) surface: u32,
}
const _: () = assert!(size_of::<LightInputs>() == 16);

impl LightInputs {
    fn bytes(&self) -> &[u8] {
        // SAFETY: repr(C), two words after a device address, no padding.
        unsafe { core::slice::from_raw_parts(core::ptr::from_ref(self).cast(), size_of::<Self>()) }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct LitDraw<'g> {
    pub(crate) pipeline: &'g Pipeline,
    pub(crate) frame: u64,
    pub(crate) strips: Option<Texture>,
    pub(crate) surface: Option<Texture>,
}

impl LightPipelines {
    pub(crate) fn new(
        device: &Device,
        bindless: &Bindless,
        format: vk::Format,
        vertex_bytes: &[u8],
        vertex_entry: &CStr,
    ) -> Result<Self, RhiError> {
        let invalid = || RhiError::Vulkan {
            call: "2D lighting SPIR-V",
            result: vk::Result::ERROR_INVALID_SHADER_NV,
        };
        let vertex = spirv_words(vertex_bytes).ok_or_else(invalid)?;
        let direct = spirv_words(DIRECT).ok_or_else(invalid)?;
        let texture = spirv_words(TEXTURE).ok_or_else(invalid)?;
        let texture_flat = spirv_words(TEXTURE_FLAT).ok_or_else(invalid)?;
        let shadow = spirv_words(SHADOW).ok_or_else(invalid)?;
        let bake = spirv_words(BAKE).ok_or_else(invalid)?;
        let formats = [format];
        let draw = |spirv, entry| {
            PipelineDesc::Graphics(GraphicsPipelineDesc {
                color_formats: &formats,
                cull_mode: vk::CullModeFlags::NONE,
                depth_test: false,
                depth_write: false,
                blend: Blend::Premultiplied,
                ..GraphicsPipelineDesc::new(
                    ShaderStageDesc {
                        spirv: &vertex,
                        entry: vertex_entry,
                    },
                    Some(ShaderStageDesc { spirv, entry }),
                )
            })
        };
        let compute = |spirv, entry| PipelineDesc::Compute {
            stage: ShaderStageDesc { spirv, entry },
            specialization: &[],
        };
        let list = LazyPipeline::describe_many(
            device,
            bindless.shared_pipeline_layout(),
            &[
                draw(&direct, c"fragmentLit"),
                draw(&texture, c"fragmentLightTexture"),
                draw(&texture_flat, c"fragmentLightTextureFlat"),
                compute(&shadow, c"shadowStrips"),
                compute(&bake, c"lightTexture"),
            ],
        );
        let [direct, texture, texture_flat, shadow, bake]: [LazyPipeline; 5] =
            list.try_into().map_err(|_| invalid())?;
        let limits = &device.adapter().limits;
        Ok(Self {
            direct,
            texture,
            texture_flat,
            shadow,
            bake,
            max_rows: limits
                .max_image_dimension2_d
                .min(limits.max_compute_work_group_count[1]),
        })
    }

    pub(crate) fn declare<'g>(
        &'g self,
        fg: &mut FrameGraph<'g>,
        bindless: &'g Bindless,
        lights: PreparedLights,
        has_normals: bool,
    ) -> Result<LitDraw<'g>, Render2dError> {
        // Resolve every pipeline first. A failed description cannot leave the
        // graph with half of a lighting pass.
        let error = |_: RhiError| Render2dError::LightingUnavailable;
        let flat_texture = lights.surface.is_some() && !has_normals;
        let pipeline = if flat_texture {
            &self.texture_flat
        } else if lights.surface.is_some() {
            &self.texture
        } else {
            &self.direct
        };
        let pipeline = pipeline.get_or_create().map_err(error)?;
        let shadows = (lights.shadow_rows != 0)
            .then(|| self.shadow.get_or_create())
            .transpose()
            .map_err(error)?;
        let bake = lights
            .surface
            .map(|_| self.bake.get_or_create())
            .transpose()
            .map_err(error)?;
        let frame = lights.address;
        let strips = shadows.map(|pipe| {
            let rows = lights.shadow_rows;
            let target = fg.create_texture(
                "2d shadow strips",
                TextureDesc::new_2d(vk::Format::R32_SFLOAT, STRIP, rows),
            );
            fg.add_pass("2d shadows")
                .write(target, Access::StorageWrite(ShaderStages::COMPUTE))
                .execute(move |ctx| {
                    let inputs = LightInputs {
                        frame,
                        strips: ctx.storage_index(target).unwrap_or(0),
                        surface: 0,
                    };
                    // SAFETY: writes one texel per invocation in the declared
                    // storage image. The graph keeps the ring slot alive.
                    unsafe {
                        bindless.bind(ctx.cmd, vk::PipelineBindPoint::COMPUTE);
                        pipe.bind(ctx.cmd);
                        bindless.push_constants(ctx.cmd, inputs.bytes());
                        ctx.device.cmd_dispatch(ctx.cmd, STRIP / 64, rows, 1);
                    }
                });
            target
        });
        let surface = lights.surface.zip(bake).map(|([width, height], pipe)| {
            let target = fg.create_texture(
                "2d light texture",
                TextureDesc::new_2d(vk::Format::R16G16B16A16_SFLOAT, width, height),
            );
            let mut pass = fg.add_pass("2d light texture");
            if let Some(strip) = strips {
                pass = pass.read(strip, Access::Sampled(ShaderStages::COMPUTE));
            }
            pass.write(target, Access::StorageWrite(ShaderStages::COMPUTE))
                .execute(move |ctx| {
                    let inputs = LightInputs {
                        frame,
                        strips: strips.and_then(|s| ctx.sampled_index(s)).unwrap_or(0),
                        surface: ctx.storage_index(target).unwrap_or(0),
                    };
                    // SAFETY: declared storage target, dispatch rounded to work groups
                    // with bounds checked in the shader. Shadows are sampled if present.
                    unsafe {
                        bindless.bind(ctx.cmd, vk::PipelineBindPoint::COMPUTE);
                        pipe.bind(ctx.cmd);
                        bindless.push_constants(ctx.cmd, inputs.bytes());
                        ctx.device
                            .cmd_dispatch(ctx.cmd, width.div_ceil(8), height.div_ceil(8), 1);
                    }
                });
            target
        });
        Ok(LitDraw {
            pipeline,
            frame,
            strips: if flat_texture { None } else { strips },
            surface,
        })
    }
}
