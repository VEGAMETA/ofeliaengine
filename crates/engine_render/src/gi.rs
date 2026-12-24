//! Global illumination from a volume of probes (ADR 0088, phase 1 of ADR 0084): a grid of
//! probes over the scene, each holding its irradiance over all directions and the
//! distances its rays reach, traced against the scene's acceleration structures
//! ([`crate::rays`]) and converged over a few updates at load (or after
//! [`ProbeGi::refresh`]); then, within [`GiSettings::rays_per_frame`], windows of probes
//! are traced again every frame, in turn, and blended in with [`GiSettings::hysteresis`]
//! (part of them in a box around the camera, which follows it first), so the light
//! follows the scene (ADR 0089). A pixel's diffuse light
//! comes from the eight probes around its surface ([`GiFrame::add_resolve_pass`]), with
//! Chebyshev visibility against their distances so light does not pass through walls.
//!
//! - **Updates** (`gi.slang`): each probe casts [`GiSettings::rays`] rays (spherical
//!   Fibonacci directions, turned at random every update); a hit is shaded with its
//!   material's albedo and emission, the sun (with a shadow ray) and, after the first
//!   update, the volume's own light (one more bounce per update); a miss sees the sky. The
//!   first [`GiSettings::bounces`] updates replace the probes' maps (the light gains a
//!   bounce each time, and the first two move probes out of geometry, the third turns off
//!   those that stay inside); the next [`GiSettings::samples`] are averaged.
//! - **Maps**: irradiance in 6 × 6 octahedral texels per probe (RGBA16F), the mean and
//!   mean square of hit distances in 14 × 14 (RG16F), each inside a one-texel border for
//!   bilinear filtering; a probe's offset from its rest position and its state in a
//!   buffer.
//! - A GPU without ray queries cannot have one: views keep the sky's light.

use crate::compute::{ComputeShader, ComputeSource, Dispatch};
use crate::environment::{Image, ImageKind};
use crate::gpu_scene::SceneFrame;
use crate::graph::{
    Access, Buffer, BufferDesc, BufferState, FrameGraph, ImportedBuffer, ShaderStages, Texture,
    TextureDesc,
};
use crate::material::MaterialFrame;
use crate::mesh::GeometryFrame;
use crate::rays::{RAY_MASK_MASKED, RAY_MASK_OPAQUE, RayFrame};
use crate::upload::UploadRing;
use core::cell::Cell;
use engine_core::math::{Mat3, Mat4, Quat, Vec3};
use engine_rhi::ash::vk;
use engine_rhi::{
    AdapterKind, Allocation, Allocator, Bindless, Device, MemoryLocation, RhiError, SamplerKind,
};

const TRACE: &[u8] = include_bytes!("../shaders/gi.giTrace.spv");
const IRRADIANCE: &[u8] = include_bytes!("../shaders/gi.giIrradiance.spv");
const MOMENTS: &[u8] = include_bytes!("../shaders/gi.giMoments.spv");
const RELOCATE: &[u8] = include_bytes!("../shaders/gi.giRelocate.spv");
const RESOLVE: &[u8] = include_bytes!("../shaders/gi.giResolve.spv");
const SAMPLE: &[u8] = include_bytes!("../shaders/gi.giSample.spv");

/// Texels per probe in the irradiance atlas (6 × 6 inside a border of one).
const IRRADIANCE_TILE: u32 = 8;
/// Texels per probe in the moments atlas (14 × 14 inside a border of one).
const MOMENTS_TILE: u32 = 16;
/// The most rays per probe in one update (`MAX_RAYS` in `gi.slang`).
pub const MAX_RAYS: u32 = 256;
/// Atlas sides are at most this many texels: probes along x times along y, and along z,
/// are at most this over [`MOMENTS_TILE`].
const MAX_ATLAS: u32 = 16_384;
/// The most probes in a volume.
pub const MAX_PROBES: u32 = 32_768;
/// Updates that move probes out of geometry (the next one turns off those still inside).
const RELOCATING_UPDATES: u32 = 2;
/// Probes along each axis of the box around the camera that [`GiSettings::local_share`]
/// keeps fresh (fewer where the volume has fewer).
pub const LOCAL_BOX: [u32; 3] = [8, 4, 8];

/// The format of the irradiance a resolve pass writes.
pub const GI_FORMAT: vk::Format = vk::Format::R16G16B16A16_SFLOAT;

/// The probes' grid: probe `(x, y, z)` rests at `origin + (x, y, z) × spacing`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProbeGrid {
    /// The rest position of probe `(0, 0, 0)`.
    pub origin: Vec3,
    /// Distance between neighbouring probes along each axis.
    pub spacing: Vec3,
    /// Probes along each axis (at least 2).
    pub counts: [u32; 3],
}

impl ProbeGrid {
    /// Probes over the box `min..max`, at most `spacing` apart (the outer ones on its
    /// faces, at least two per axis), and at most `max_probes` of them (capped at
    /// [`MAX_PROBES`]; the spacing grows to fit). Non-finite or extreme inputs are
    /// sanitized so counts and atlas dimensions never overflow.
    pub fn covering(min: Vec3, max: Vec3, spacing: f32, max_probes: u32) -> Self {
        let sanitize = |v: Vec3| {
            Vec3::new(
                if v.x.is_finite() { v.x } else { 0.0 },
                if v.y.is_finite() { v.y } else { 0.0 },
                if v.z.is_finite() { v.z } else { 0.0 },
            )
        };
        let min = sanitize(min);
        let max = sanitize(max);
        // Compute spans in f64 so `max - min` never overflows f32 for extreme coordinates,
        // and keep spans bounded so the resulting spacing stays finite in f32.
        const MIN_EXTENT: f64 = 1e-3;
        const MAX_EXTENT: f64 = 1e30;
        let size = [
            (f64::from(max.x) - f64::from(min.x)).clamp(MIN_EXTENT, MAX_EXTENT),
            (f64::from(max.y) - f64::from(min.y)).clamp(MIN_EXTENT, MAX_EXTENT),
            (f64::from(max.z) - f64::from(min.z)).clamp(MIN_EXTENT, MAX_EXTENT),
        ];
        let max_probes = max_probes.clamp(8, MAX_PROBES);
        let max_axis_probes = u64::from(MAX_ATLAS / MOMENTS_TILE);
        let mut step = if spacing.is_finite() {
            f64::from(spacing).max(MIN_EXTENT)
        } else if spacing.is_sign_positive() && spacing.is_infinite() {
            MAX_EXTENT
        } else {
            MIN_EXTENT
        };
        let max_size = size[0].max(size[1]).max(size[2]);
        let min_feasible_step = max_size / max_axis_probes as f64;
        if step < min_feasible_step {
            step = min_feasible_step;
        }
        loop {
            let count_axis = |extent: f64| -> Option<u32> {
                let c = (extent / step).ceil() + 1.0;
                if !c.is_finite() || c > max_axis_probes as f64 {
                    return None;
                }
                Some((c as u32).max(2))
            };
            if let (Some(cx), Some(cy), Some(cz)) = (
                count_axis(size[0]),
                count_axis(size[1]),
                count_axis(size[2]),
            ) {
                let xy = u64::from(cx).checked_mul(u64::from(cy));
                let fits = xy
                    .and_then(|xy| xy.checked_mul(u64::from(cz)))
                    .is_some_and(|total| total <= u64::from(max_probes))
                    && xy
                        .and_then(|xy| xy.checked_mul(u64::from(MOMENTS_TILE)))
                        .is_some_and(|w| w <= u64::from(MAX_ATLAS))
                    && u64::from(cz)
                        .checked_mul(u64::from(MOMENTS_TILE))
                        .is_some_and(|h| h <= u64::from(MAX_ATLAS));
                if fits {
                    let counts = [cx, cy, cz];
                    let spaces = [f64::from(cx - 1), f64::from(cy - 1), f64::from(cz - 1)];
                    return Self {
                        origin: min,
                        spacing: Vec3::new(
                            (size[0] / spaces[0]) as f32,
                            (size[1] / spaces[1]) as f32,
                            (size[2] / spaces[2]) as f32,
                        ),
                        counts,
                    };
                }
            }
            step *= 1.1;
            if !step.is_finite() || step >= max_size {
                return Self {
                    origin: min,
                    spacing: Vec3::new(size[0] as f32, size[1] as f32, size[2] as f32),
                    counts: [2, 2, 2],
                };
            }
        }
    }

    /// Probes in the grid.
    pub fn probe_count(&self) -> u32 {
        self.counts[0]
            .saturating_mul(self.counts[1])
            .saturating_mul(self.counts[2])
    }

    /// The far corner: the rest position of the last probe.
    pub fn max(&self) -> Vec3 {
        self.origin
            + self.spacing
                * Vec3::new(
                    (self.counts[0] - 1) as f32,
                    (self.counts[1] - 1) as f32,
                    (self.counts[2] - 1) as f32,
                )
    }
}

/// How a [`ProbeGi`] converges.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GiSettings {
    /// Rays per probe in each update (32 to [`MAX_RAYS`]).
    pub rays: u32,
    /// Updates whose result replaces the maps: each adds a bounce of light; the first two
    /// also move probes out of geometry (at least 3).
    pub bounces: u32,
    /// Updates averaged after them (more: less noise).
    pub samples: u32,
    /// Updates declared per frame while converging.
    pub updates_per_frame: u32,
    /// How far a surface point is moved before the probes are looked up, along its normal
    /// and towards the eye, as fractions of the smallest spacing.
    pub normal_bias: f32,
    /// See [`Self::normal_bias`].
    pub view_bias: f32,
    /// Rays traced every frame once converged (0: none, the light stays as it converged):
    /// the window of `rays_per_frame / rays` probes after the last one, in turn, each
    /// blended in with [`Self::hysteresis`].
    pub rays_per_frame: u32,
    /// The share of a probe's light an update after convergence keeps (0 to 1): higher
    /// is smoother, slower to follow a change.
    pub hysteresis: f32,
    /// The share of [`Self::rays_per_frame`] spent on the box of probes around the camera
    /// ([`LOCAL_BOX`], each traced at most once a frame); the rest goes round the whole
    /// volume.
    pub local_share: f32,
    /// Pixels per resolved sample along each axis (1, 2 or 4): the resolve pass evaluates
    /// the probes once per `scale` × `scale` pixels and the shading takes each pixel's
    /// light from the samples around it whose surfaces are at its distance (diffuse light
    /// is smooth; the probes' cost is in their texture reads).
    pub resolve_scale: u32,
}

impl Default for GiSettings {
    fn default() -> Self {
        Self {
            rays: 128,
            bounces: 3,
            samples: 8,
            updates_per_frame: 1,
            normal_bias: 0.06,
            view_bias: 0.24,
            rays_per_frame: 1 << 17,
            hysteresis: 0.9,
            local_share: 0.5,
            resolve_scale: 2,
        }
    }
}

impl GiSettings {
    /// The defaults for `device`: a resolve scale of 4 on integrated GPUs (on a two-CU
    /// Radeon, Sponza's resolve at 1920 × 1080 takes 4.2 ms at a scale of 2 and 1.7 ms
    /// at 4), 2 on discrete ones (an RTX 4060 Ti: 93 µs); 8,192 rays a frame on
    /// integrated GPUs, 131,072 on discrete ones.
    pub fn for_device(device: &Device) -> Self {
        let integrated = matches!(
            device.adapter().kind,
            AdapterKind::Integrated | AdapterKind::Cpu
        );
        Self {
            resolve_scale: if integrated { 4 } else { 2 },
            rays_per_frame: if integrated { 1 << 13 } else { 1 << 17 },
            ..Self::default()
        }
    }

    /// Total convergence updates required before steady-state windowing
    /// (`bounces.max(3) + samples`).
    pub fn updates_total(&self) -> u32 {
        self.bounces.max(3) + self.samples
    }

    fn updates(&self) -> u32 {
        self.updates_total()
    }
}

/// What a volume's rays see where they hit nothing.
#[derive(Debug, Clone, Copy)]
pub enum GiSky {
    /// The same radiance in every direction.
    Flat(Vec3),
    /// A radiance cube (in the frame's graph, its bindless index) times `intensity`, and
    /// the address of its nine irradiance harmonics (9 × 16 bytes).
    Cube {
        /// The cube.
        texture: Texture,
        /// Its bindless index.
        index: u32,
        /// Radiance multiplier.
        intensity: f32,
        /// Its irradiance harmonics.
        sh: vk::DeviceAddress,
    },
}

/// `GiVolume` in `gi.slang` (96 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
pub(crate) struct GiVolumeData {
    pub(crate) origin: [f32; 4],
    pub(crate) spacing: [f32; 4],
    pub(crate) inv_spacing: [f32; 4],
    pub(crate) counts: [u32; 4],
    pub(crate) atlas: [f32; 4],
    pub(crate) irradiance: u32,
    pub(crate) moments: u32,
    pub(crate) sampler: u32,
    pub(crate) view_bias: f32,
}

/// `TraceFrame` in `gi.slang` (272 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct TraceFrame {
    volume: GiVolumeData,
    rotation: [[f32; 4]; 3],
    sun_direction: [f32; 4],
    sun_color: [f32; 4],
    sky: [f32; 4],
    accel: u64,
    sky_cube: u32,
    rays: u32,
    mask: u32,
    bounce: u32,
    linear_sampler: u32,
    first_probe: u32,
    window: u32,
    _pad0: [u32; 3],
    box_origin: [u32; 4],
    box_size: [u32; 4],
}

/// `TracePush` in `gi.slang` (72 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct TracePush {
    frame: u64,
    probes: u64,
    results: u64,
    instances: u64,
    batches: u64,
    positions: u64,
    attributes: u64,
    indices: u64,
    materials: u64,
}

/// `BlendPush` in `gi.slang` (40 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct BlendPush {
    frame: u64,
    results: u64,
    probes: u64,
    alpha: f32,
    target: u32,
    classify: u32,
    _pad: u32,
}

/// `ResolveFrame` in `gi.slang` (208 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct ResolveFrame {
    volume: GiVolumeData,
    world_from_clip: [f32; 16],
    eye: [f32; 4],
    ndc_per_pixel: [f32; 2],
    size: [u32; 2],
    intensity: f32,
    scale: u32,
    low_size: [u32; 2],
}

/// `ResolvePush` in `gi.slang` (32 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct ResolvePush {
    frame: u64,
    probes: u64,
    sh: u64,
    depth: u32,
    target: u32,
}

/// `SamplePush` in `gi.slang` (40 bytes).
#[derive(Debug, Clone, Copy, Default, bytemuck::Pod, bytemuck::Zeroable)]
#[repr(C)]
struct SamplePush {
    frame: u64,
    probes: u64,
    points: u64,
    out: u64,
    count: u32,
    _pad: u32,
}

const _: () = assert!(size_of::<GiVolumeData>() == 96);
const _: () = assert!(size_of::<TraceFrame>() == 272);
const _: () = assert!(size_of::<ResolveFrame>() == 208);

/// A buffer of the volume's, kept across frames.
#[derive(Debug)]
struct Persistent {
    buffer: vk::Buffer,
    allocation: Option<Allocation>,
    address: vk::DeviceAddress,
    size: u64,
    state: Cell<BufferState>,
}

impl Persistent {
    fn new(device: &Device, allocator: &mut Allocator, size: u64) -> Result<Self, RhiError> {
        let (buffer, allocation) = allocator.create_buffer(
            &vk::BufferCreateInfo::default().size(size).usage(
                vk::BufferUsageFlags::STORAGE_BUFFER
                    | vk::BufferUsageFlags::SHADER_DEVICE_ADDRESS
                    | vk::BufferUsageFlags::TRANSFER_DST,
            ),
            MemoryLocation::Device,
        )?;
        // SAFETY: created with the device address usage.
        let address = unsafe {
            device
                .raw()
                .get_buffer_device_address(&vk::BufferDeviceAddressInfo::default().buffer(buffer))
        };
        Ok(Self {
            buffer,
            allocation: Some(allocation),
            address,
            size,
            state: Cell::new(BufferState::idle()),
        })
    }

    /// Imports it into `fg`, left readable by compute shaders.
    fn import<'g>(&self, fg: &mut FrameGraph<'g>, name: &'static str) -> Buffer {
        let final_state = BufferState {
            stages: vk::PipelineStageFlags2::COMPUTE_SHADER,
            access: vk::AccessFlags2::SHADER_STORAGE_READ,
        };
        let buffer = fg.import_buffer(
            name,
            ImportedBuffer {
                buffer: self.buffer,
                size: self.size,
                address: self.address,
                initial: self.state.get(),
                final_state: Some(final_state),
            },
        );
        self.state.set(final_state);
        buffer
    }

    /// # Safety
    ///
    /// The GPU no longer uses the buffer.
    unsafe fn destroy(&mut self, allocator: &mut Allocator) {
        if let Some(allocation) = self.allocation.take() {
            // SAFETY: guaranteed by the caller.
            unsafe { allocator.destroy_buffer(self.buffer, allocation) };
        }
    }
}

/// A volume of probes and its passes (see the module documentation).
pub struct ProbeGi {
    grid: ProbeGrid,
    settings: GiSettings,
    trace: ComputeShader<TracePush>,
    irradiance_pass: ComputeShader<BlendPush>,
    moments_pass: ComputeShader<BlendPush>,
    relocate: ComputeShader<BlendPush>,
    resolve: ComputeShader<ResolvePush>,
    sample: ComputeShader<SamplePush>,
    irradiance: Image,
    moments: Image,
    /// Per probe: offset from its rest position (xyz) and state (w: 0 on, 1 off).
    probes: Persistent,
    /// Whether the probes were reset (the first update resets them).
    cleared: Cell<bool>,
    /// Whether the maps have a layout (a frame's graph gave them one).
    defined: Cell<bool>,
    /// Updates done since the volume was made or refreshed.
    updates: Cell<u32>,
    /// Updates ever done: the random rotations' sequence.
    serial: Cell<u64>,
    /// The first probe of the next window traced once converged.
    next_probe: Cell<u32>,
    /// The same in the box around the camera (an index in the box).
    next_local: Cell<u32>,
}

impl core::fmt::Debug for ProbeGi {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ProbeGi")
            .field("grid", &self.grid)
            .field("settings", &self.settings)
            .field("updates", &self.updates.get())
            .finish_non_exhaustive()
    }
}

/// splitmix64: the random numbers of the rotations.
fn mix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// A uniformly random rotation (Shoemake 1992) for update `serial`, as matrix rows.
fn rotation(serial: u64) -> [[f32; 4]; 3] {
    let unit =
        |k: u64| (mix(serial.wrapping_mul(3).wrapping_add(k)) >> 40) as f32 / (1u64 << 24) as f32;
    let (u1, u2, u3) = (unit(0), unit(1), unit(2));
    let tau = core::f32::consts::TAU;
    let q = Quat::from_xyzw(
        (1.0 - u1).sqrt() * (tau * u2).sin(),
        (1.0 - u1).sqrt() * (tau * u2).cos(),
        u1.sqrt() * (tau * u3).sin(),
        u1.sqrt() * (tau * u3).cos(),
    )
    .normalize();
    let m = Mat3::from_quat(q);
    let row = |i: usize| {
        let r = m.row(i);
        [r.x, r.y, r.z, 0.0]
    };
    [row(0), row(1), row(2)]
}

impl ProbeGi {
    /// Makes the volume's maps and buffers; nothing is traced before
    /// [`GiFrame::add_update_passes`]. Fails on a device without ray queries.
    pub fn new(
        device: &Device,
        allocator: &mut Allocator,
        bindless: &Bindless,
        grid: ProbeGrid,
        settings: GiSettings,
    ) -> Result<Self, RhiError> {
        if device.ray_query().is_none() {
            return Err(RhiError::Vulkan {
                call: "probe GI (ray queries are not enabled)",
                result: vk::Result::ERROR_FEATURE_NOT_PRESENT,
            });
        }
        let settings = GiSettings {
            rays: settings.rays.clamp(32, MAX_RAYS),
            bounces: settings.bounces.max(3),
            updates_per_frame: settings.updates_per_frame.max(1),
            resolve_scale: match settings.resolve_scale {
                0 | 1 => 1,
                2 | 3 => 2,
                _ => 4,
            },
            ..settings
        };
        let [trace] = ComputeSource::create_all(
            device,
            bindless,
            [ComputeSource::new(TRACE, c"giTrace", &[])?],
        )?;
        let [irradiance_pass, moments_pass, relocate] = ComputeSource::create_all(
            device,
            bindless,
            [
                ComputeSource::new(IRRADIANCE, c"giIrradiance", &[])?,
                ComputeSource::new(MOMENTS, c"giMoments", &[])?,
                ComputeSource::new(RELOCATE, c"giRelocate", &[])?,
            ],
        )?;
        let [resolve] = ComputeSource::create_all(
            device,
            bindless,
            [ComputeSource::new(RESOLVE, c"giResolve", &[])?],
        )?;
        let [sample] = ComputeSource::create_all(
            device,
            bindless,
            [ComputeSource::new(SAMPLE, c"giSample", &[])?],
        )?;
        let [x, y, z] = grid.counts;
        let irradiance = Image::new(
            device,
            allocator,
            bindless,
            vk::Format::R16G16B16A16_SFLOAT,
            x * y * IRRADIANCE_TILE,
            z * IRRADIANCE_TILE,
            1,
            ImageKind::Flat,
        )?;
        let moments = Image::new(
            device,
            allocator,
            bindless,
            vk::Format::R16G16_SFLOAT,
            x * y * MOMENTS_TILE,
            z * MOMENTS_TILE,
            1,
            ImageKind::Flat,
        )?;
        let count = u64::from(grid.probe_count());
        let probes = Persistent::new(device, allocator, count * 16)?;
        Ok(Self {
            grid,
            settings,
            trace,
            irradiance_pass,
            moments_pass,
            relocate,
            resolve,
            sample,
            irradiance,
            moments,
            probes,
            cleared: Cell::new(false),
            defined: Cell::new(false),
            updates: Cell::new(0),
            serial: Cell::new(0),
            next_probe: Cell::new(0),
            next_local: Cell::new(0),
        })
    }

    /// The grid.
    pub fn grid(&self) -> ProbeGrid {
        self.grid
    }

    /// The settings (as clamped when made).
    pub fn settings(&self) -> GiSettings {
        self.settings
    }

    /// Whether the volume has converged: no updates are left.
    pub fn is_converged(&self) -> bool {
        self.updates.get() >= self.settings.updates()
    }

    /// Updates done since it was made or refreshed.
    pub fn updates_done(&self) -> u32 {
        self.updates.get()
    }

    /// Total updates needed to finish convergence.
    pub fn updates_total(&self) -> u32 {
        self.settings.updates_total()
    }

    /// Whether any update was declared (in this frame's graph or an earlier one): until
    /// then its maps hold nothing to read.
    pub fn has_light(&self) -> bool {
        self.serial.get() > 0
    }

    /// Whether this frame traces: while converging, and after with a ray budget.
    pub fn needs_updates(&self) -> bool {
        !self.is_converged() || self.settings.rays_per_frame > 0
    }

    /// Probes traced in a frame once converged (both windows), at most as many as the
    /// volume has.
    pub fn window(&self) -> u32 {
        (self.settings.rays_per_frame / self.settings.rays).clamp(1, self.grid.probe_count())
    }

    /// The next update's random rotation number.
    fn next_serial(&self) -> u64 {
        let serial = self.serial.get();
        self.serial.set(serial + 1);
        serial
    }

    /// The box of probes around `eye` that converged updates keep fresh first: its first
    /// probe's grid coordinates and its probes along each axis.
    fn local_box(&self, eye: Vec3) -> ([u32; 3], [u32; 3]) {
        let g = &self.grid;
        let cell = ((eye - g.origin) / g.spacing).floor();
        let mut origin = [0; 3];
        let mut size = [0; 3];
        for axis in 0..3 {
            let count = g.counts[axis];
            size[axis] = LOCAL_BOX[axis].min(count);
            let center = cell[axis].clamp(0.0, (count - 1) as f32) as u32;
            origin[axis] = center
                .saturating_sub(size[axis] / 2)
                .min(count - size[axis]);
        }
        (origin, size)
    }

    /// Converges again from the next frame on (the light or the scene changed): the
    /// probes are traced afresh, from where they were moved.
    pub fn refresh(&self) {
        self.updates.set(0);
    }

    /// Bytes of the maps and the probes' buffer, kept between frames. (The rays of an
    /// update live in the frame's graph, only in frames that update the volume:
    /// [`Self::rays_bytes`].)
    pub fn memory_bytes(&self) -> u64 {
        let [x, y, z] = self.grid.counts;
        let texels = |tile: u32| u64::from(x * y * tile) * u64::from(z * tile);
        texels(IRRADIANCE_TILE) * 8 + texels(MOMENTS_TILE) * 4 + self.probes.size
    }

    /// Bytes of an update's rays while converging (every probe): a transient buffer of the
    /// frames that update the volume ([`Self::window`]'s probes once converged).
    pub fn rays_bytes(&self) -> u64 {
        u64::from(self.grid.probe_count()) * u64::from(self.settings.rays) * 8
    }

    /// Imports the volume's maps and buffers into this frame's graph, once: every pass of
    /// the frame that updates or reads the volume goes through the returned frame.
    pub fn begin_frame<'g>(&'g self, fg: &mut FrameGraph<'g>) -> GiFrame<'g> {
        let frame = GiFrame {
            gi: self,
            irradiance: self.irradiance.import(fg, "gi irradiance atlas"),
            moments: self.moments.import(fg, "gi moments atlas"),
            probes: self.probes.import(fg, "gi probes"),
        };
        // The first frame gives the maps a layout (their contents stay undefined until
        // the first update replaces them): an import no pass uses would leave them
        // undefined while the next import takes them as readable.
        if !self.defined.replace(true) {
            fg.add_pass("gi maps layout")
                .write(
                    frame.irradiance,
                    Access::StorageWrite(ShaderStages::COMPUTE),
                )
                .write(frame.moments, Access::StorageWrite(ShaderStages::COMPUTE));
        }
        frame
    }

    pub(crate) fn volume_data(&self) -> GiVolumeData {
        let g = &self.grid;
        let smallest = g.spacing.min_element();
        let reach = 1.5 * g.spacing.length();
        let [x, y, z] = g.counts;
        GiVolumeData {
            origin: [g.origin.x, g.origin.y, g.origin.z, reach],
            spacing: [g.spacing.x, g.spacing.y, g.spacing.z, smallest],
            inv_spacing: [
                1.0 / g.spacing.x,
                1.0 / g.spacing.y,
                1.0 / g.spacing.z,
                self.settings.normal_bias * smallest,
            ],
            counts: [x, y, z, x * y * z],
            atlas: [
                1.0 / (x * y * IRRADIANCE_TILE) as f32,
                1.0 / (z * IRRADIANCE_TILE) as f32,
                1.0 / (x * y * MOMENTS_TILE) as f32,
                1.0 / (z * MOMENTS_TILE) as f32,
            ],
            irradiance: self.irradiance.sampled,
            moments: self.moments.sampled,
            sampler: Bindless::sampler(SamplerKind::LinearClamp),
            view_bias: self.settings.view_bias * smallest,
        }
    }

    /// Frees the maps and buffers.
    ///
    /// # Safety
    ///
    /// The GPU no longer uses them.
    pub unsafe fn destroy(
        &mut self,
        device: &Device,
        allocator: &mut Allocator,
        bindless: &Bindless,
    ) {
        // SAFETY: guaranteed by the caller.
        unsafe {
            self.irradiance
                .destroy(device.raw(), allocator, bindless, 0);
            self.moments.destroy(device.raw(), allocator, bindless, 0);
            self.probes.destroy(allocator);
        }
    }
}

/// A volume in one frame's graph ([`ProbeGi::begin_frame`]).
#[derive(Debug, Clone, Copy)]
pub struct GiFrame<'g> {
    gi: &'g ProbeGi,
    /// The irradiance atlas.
    pub irradiance: Texture,
    /// The moments atlas.
    pub moments: Texture,
    /// The probes' offsets and states.
    pub probes: Buffer,
}

impl<'g> GiFrame<'g> {
    /// Whether the volume has converged ([`ProbeGi::is_converged`]).
    pub fn is_converged(&self) -> bool {
        self.gi.is_converged()
    }

    /// Whether its maps hold light ([`ProbeGi::has_light`]).
    pub fn has_light(&self) -> bool {
        self.gi.has_light()
    }

    /// Whether this frame traces ([`ProbeGi::needs_updates`]).
    pub fn needs_updates(&self) -> bool {
        self.gi.needs_updates()
    }

    /// Pixels per resolved sample along each axis ([`GiSettings::resolve_scale`]).
    pub fn resolve_scale(&self) -> u32 {
        self.gi.settings.resolve_scale
    }

    /// Packed volume description for GPU shaders.
    pub(crate) fn volume_data(&self) -> GiVolumeData {
        self.gi.volume_data()
    }

    /// Total number of probes in the volume grid.
    pub(crate) fn probe_count(&self) -> u32 {
        self.gi.grid.probe_count()
    }

    /// Declares this frame's updates: while the volume converges, rays from every probe
    /// ([`GiSettings::updates_per_frame`] times); then, with a ray budget, from a window
    /// of the box of probes around `eye` (the camera) and a window of the whole volume.
    /// Rays are traced against `rays`' top level, their hits shaded from the GPU scene's
    /// instances, the geometry pool and the materials, lit by the sun (a unit vector
    /// towards it and its color, or `None`) and the volume's own light, misses lit by
    /// `sky`.
    #[allow(clippy::too_many_arguments)]
    pub fn add_update_passes(
        &self,
        fg: &mut FrameGraph<'g>,
        ring: &mut UploadRing,
        bindless: &'g Bindless,
        rays: &RayFrame<'g>,
        scene: &SceneFrame<'g>,
        geometry: &GeometryFrame<'g>,
        materials: &MaterialFrame<'g>,
        eye: Vec3,
        sun: Option<(Vec3, Vec3)>,
        sky: GiSky,
    ) -> Result<(), RhiError> {
        let gi = self.gi;
        if !gi.needs_updates() {
            return Ok(());
        }
        engine_profiler::zone!("render::GiFrame::add_update_passes");
        let probes = self.probes;
        // While converging, every probe in each update; then the windows the ray budget
        // pays for, once a frame: around the camera, and in turn over the whole volume.
        let converging = !gi.is_converged();
        let count = gi.grid.probe_count();
        let (box_origin, box_dims) = gi.local_box(eye);
        let box_count = box_dims[0] * box_dims[1] * box_dims[2];
        let budget = gi.window();
        let local = if converging {
            0
        } else {
            ((budget as f32 * gi.settings.local_share.clamp(0.0, 1.0)) as u32).min(box_count)
        };
        let global = if converging { count } else { budget - local };
        // Each update's rays: radiance and distance as four halves per ray, by slot in its
        // window, read by the blend passes of the same update.
        let results = fg.create_buffer(
            "gi rays",
            BufferDesc {
                size: u64::from(global.max(local)) * u64::from(gi.settings.rays) * 8,
            },
        );
        if !gi.cleared.get() {
            gi.cleared.set(true);
            // Every probe on, at rest. (The maps need no clearing: the first update
            // replaces them without reading them.)
            fg.add_pass("gi probes reset")
                .write(probes, Access::TransferWrite)
                .execute(move |ctx| {
                    // SAFETY: recording outside a rendering scope; the graph made the
                    // buffer a transfer destination.
                    unsafe {
                        ctx.device.cmd_fill_buffer(
                            ctx.cmd,
                            ctx.buffer(probes),
                            0,
                            vk::WHOLE_SIZE,
                            0,
                        );
                    }
                });
        }
        let (sun_direction, sun_color) = sun.map_or(([0.0; 4], [0.0; 4]), |(to_sun, color)| {
            let d = to_sun.normalize_or(Vec3::Y);
            ([d.x, d.y, d.z, 1.0], [color.x, color.y, color.z, 0.0])
        });
        let (sky_rgb, sky_cube, sky_texture) = match sky {
            GiSky::Flat(radiance) => ([radiance.x, radiance.y, radiance.z, 0.0], u32::MAX, None),
            GiSky::Cube {
                texture,
                index,
                intensity,
                ..
            } => ([0.0, 0.0, 0.0, intensity], index, Some(texture)),
        };
        let base = TraceFrame {
            volume: gi.volume_data(),
            sun_direction,
            sun_color,
            sky: sky_rgb,
            accel: rays.address,
            sky_cube,
            rays: gi.settings.rays,
            mask: RAY_MASK_OPAQUE | RAY_MASK_MASKED,
            linear_sampler: Bindless::sampler(SamplerKind::LinearClamp),
            ..TraceFrame::default()
        };
        let update = |fg: &mut FrameGraph<'g>,
                      ring: &mut UploadRing,
                      frame: TraceFrame,
                      alpha: f32,
                      relocation: Option<bool>|
         -> Result<(), RhiError> {
            self.add_update(
                fg,
                ring,
                bindless,
                rays,
                scene,
                geometry,
                materials,
                results,
                sky_texture,
                frame,
                alpha,
                relocation,
            )
        };
        if converging {
            let total = gi.settings.updates();
            for _ in 0..gi.settings.updates_per_frame {
                let number = gi.updates.get();
                if number >= total {
                    break;
                }
                gi.updates.set(number + 1);
                // The first updates replace the maps (the light gains a bounce each time);
                // the rest are averaged. The first two move probes out of geometry, the
                // third turns off those still inside.
                let alpha = if number < gi.settings.bounces {
                    1.0
                } else {
                    1.0 / (number - gi.settings.bounces + 1) as f32
                };
                let frame = TraceFrame {
                    rotation: rotation(gi.next_serial()),
                    bounce: u32::from(number > 0),
                    window: count,
                    ..base
                };
                let relocation =
                    (number <= RELOCATING_UPDATES).then_some(number == RELOCATING_UPDATES);
                update(fg, ring, frame, alpha, relocation)?;
            }
            return Ok(());
        }
        let alpha = 1.0 - gi.settings.hysteresis.clamp(0.0, 1.0);
        if local > 0 {
            let first = gi.next_local.get() % box_count;
            gi.next_local.set((first + local) % box_count);
            let frame = TraceFrame {
                rotation: rotation(gi.next_serial()),
                bounce: 1,
                first_probe: first,
                window: local,
                box_origin: [box_origin[0], box_origin[1], box_origin[2], 1],
                box_size: [box_dims[0], box_dims[1], box_dims[2], box_count],
                ..base
            };
            update(fg, ring, frame, alpha, None)?;
        }
        if global > 0 {
            let first = gi.next_probe.get();
            gi.next_probe.set((first + global) % count);
            let frame = TraceFrame {
                rotation: rotation(gi.next_serial()),
                bounce: 1,
                first_probe: first,
                window: global,
                ..base
            };
            update(fg, ring, frame, alpha, None)?;
        }
        Ok(())
    }

    /// Declares one update: `frame`'s window of probes traced into `results`, blended into
    /// the maps with `alpha` (1: replaced), then, with `relocation`, probes moved
    /// (`Some(false)`) or classified (`Some(true)`).
    #[allow(clippy::too_many_arguments)]
    fn add_update(
        &self,
        fg: &mut FrameGraph<'g>,
        ring: &mut UploadRing,
        bindless: &'g Bindless,
        rays: &RayFrame<'g>,
        scene: &SceneFrame<'g>,
        geometry: &GeometryFrame<'g>,
        materials: &MaterialFrame<'g>,
        results: Buffer,
        sky_texture: Option<Texture>,
        frame: TraceFrame,
        alpha: f32,
        relocation: Option<bool>,
    ) -> Result<(), RhiError> {
        let gi = self.gi;
        let (irradiance, moments, probes) = (self.irradiance, self.moments, self.probes);
        let window = frame.window;
        let frame = ring.push(&[frame]).ok_or(RhiError::Vulkan {
            call: "probe GI's update constants (upload ring full)",
            result: vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
        })?;
        let batches = rays.batches;
        let current = scene.current;
        let positions = geometry.position_address();
        let (attributes, indices) = (geometry.attributes, geometry.indices);
        let material_table = materials.buffer;
        let mut trace = fg
            .add_compute("gi trace", bindless)
            .read(
                rays.tlas,
                Access::AccelerationStructureRead(ShaderStages::COMPUTE),
            )
            .read(current, Access::StorageRead(ShaderStages::COMPUTE))
            .read(attributes, Access::StorageRead(ShaderStages::COMPUTE))
            .read(indices, Access::StorageRead(ShaderStages::COMPUTE))
            .read(material_table, Access::StorageRead(ShaderStages::COMPUTE))
            .read(probes, Access::StorageRead(ShaderStages::COMPUTE))
            .read(irradiance, Access::Sampled(ShaderStages::COMPUTE))
            .read(moments, Access::Sampled(ShaderStages::COMPUTE))
            .write(results, Access::StorageWrite(ShaderStages::COMPUTE));
        if let Some(texture) = sky_texture {
            trace = trace.read(texture, Access::Sampled(ShaderStages::COMPUTE));
        }
        trace.dispatch(
            &gi.trace,
            Dispatch::Threads([window * gi.settings.rays, 1, 1]),
            move |ctx| {
                Some(TracePush {
                    frame,
                    probes: ctx.address(probes),
                    results: ctx.address(results),
                    instances: ctx.address(current),
                    batches,
                    positions,
                    attributes: ctx.address(attributes),
                    indices: ctx.address(indices),
                    materials: ctx.address(material_table),
                })
            },
        );
        let blend = |target: u32| BlendPush {
            frame,
            alpha,
            target,
            ..BlendPush::default()
        };
        let irradiance_push = blend(gi.irradiance.storage[0]);
        fg.add_compute("gi irradiance", bindless)
            .read(results, Access::StorageRead(ShaderStages::COMPUTE))
            .read(irradiance, Access::StorageReadWrite(ShaderStages::COMPUTE))
            .dispatch(
                &gi.irradiance_pass,
                Dispatch::Groups([window, 1, 1]),
                move |ctx| {
                    Some(BlendPush {
                        results: ctx.address(results),
                        probes: ctx.address(probes),
                        ..irradiance_push
                    })
                },
            );
        let moments_push = blend(gi.moments.storage[0]);
        fg.add_compute("gi moments", bindless)
            .read(results, Access::StorageRead(ShaderStages::COMPUTE))
            .read(moments, Access::StorageReadWrite(ShaderStages::COMPUTE))
            .dispatch(
                &gi.moments_pass,
                Dispatch::Groups([window, 1, 1]),
                move |ctx| {
                    Some(BlendPush {
                        results: ctx.address(results),
                        probes: ctx.address(probes),
                        ..moments_push
                    })
                },
            );
        if let Some(classify) = relocation {
            let relocate_push = BlendPush {
                classify: u32::from(classify),
                ..blend(0)
            };
            fg.add_compute("gi relocate", bindless)
                .read(results, Access::StorageRead(ShaderStages::COMPUTE))
                .read(probes, Access::StorageReadWrite(ShaderStages::COMPUTE))
                .dispatch(
                    &gi.relocate,
                    Dispatch::Threads([window, 1, 1]),
                    move |ctx| {
                        Some(BlendPush {
                            results: ctx.address(results),
                            probes: ctx.address(probes),
                            ..relocate_push
                        })
                    },
                );
        }
        Ok(())
    }

    /// Declares a pass writing the diffuse irradiance of one sample per
    /// [`GiSettings::resolve_scale`]² pixels ([`GI_FORMAT`]: rgb, and in a the distance
    /// from `eye` of the surface it was resolved at, 0 for the sky) from `depth` (the
    /// view's, `size` pixels, drawn by `clip_from_world` from `eye`), the sky's
    /// irradiance harmonics (`sh`, 9 × 16 bytes, times `intensity`) outside the volume.
    /// Returns the samples (`size` divided by the scale, rounded up), which the GI
    /// shading reads four at a time.
    #[allow(clippy::too_many_arguments)]
    pub fn add_resolve_pass(
        &self,
        fg: &mut FrameGraph<'g>,
        ring: &mut UploadRing,
        bindless: &'g Bindless,
        depth: Texture,
        size: [u32; 2],
        clip_from_world: Mat4,
        eye: Vec3,
        sh: vk::DeviceAddress,
        intensity: f32,
    ) -> Result<Texture, RhiError> {
        let gi = self.gi;
        let (irradiance, moments, probes) = (self.irradiance, self.moments, self.probes);
        let scale = gi.settings.resolve_scale;
        let low_size = [size[0].div_ceil(scale), size[1].div_ceil(scale)];
        let frame = ResolveFrame {
            volume: gi.volume_data(),
            world_from_clip: clip_from_world.inverse().to_cols_array(),
            eye: [eye.x, eye.y, eye.z, 0.0],
            ndc_per_pixel: [2.0 / size[0] as f32, 2.0 / size[1] as f32],
            size,
            intensity,
            scale,
            low_size,
        };
        let frame = ring.push(&[frame]).ok_or(RhiError::Vulkan {
            call: "probe GI's resolve constants (upload ring full)",
            result: vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
        })?;
        let target = fg.create_texture(
            "gi samples",
            TextureDesc::new_2d(GI_FORMAT, low_size[0], low_size[1]),
        );
        fg.add_compute("gi resolve", bindless)
            .read(depth, Access::Sampled(ShaderStages::COMPUTE))
            .read(irradiance, Access::Sampled(ShaderStages::COMPUTE))
            .read(moments, Access::Sampled(ShaderStages::COMPUTE))
            .read(probes, Access::StorageRead(ShaderStages::COMPUTE))
            .write(target, Access::StorageWrite(ShaderStages::COMPUTE))
            .dispatch(
                &gi.resolve,
                Dispatch::Threads([low_size[0], low_size[1], 1]),
                move |ctx| {
                    Some(ResolvePush {
                        frame,
                        probes: ctx.address(probes),
                        sh,
                        depth: ctx.sampled_index(depth)?,
                        target: ctx.storage_index(target)?,
                    })
                },
            );
        Ok(target)
    }

    /// Declares a pass writing the irradiance at `count` points (`points`: per point two
    /// `[f32; 4]`, its position then its normal, written before the frame) into `out`
    /// (per point rgb irradiance and a coverage): tests.
    pub fn add_sample_pass(
        &self,
        fg: &mut FrameGraph<'g>,
        ring: &mut UploadRing,
        bindless: &'g Bindless,
        points: vk::DeviceAddress,
        count: u32,
        out: Buffer,
    ) -> Result<(), RhiError> {
        let gi = self.gi;
        let (irradiance, moments, probes) = (self.irradiance, self.moments, self.probes);
        let frame = TraceFrame {
            volume: gi.volume_data(),
            ..TraceFrame::default()
        };
        let frame = ring.push(&[frame]).ok_or(RhiError::Vulkan {
            call: "probe GI's sample constants (upload ring full)",
            result: vk::Result::ERROR_OUT_OF_DEVICE_MEMORY,
        })?;
        fg.add_compute("gi sample", bindless)
            .read(irradiance, Access::Sampled(ShaderStages::COMPUTE))
            .read(moments, Access::Sampled(ShaderStages::COMPUTE))
            .read(probes, Access::StorageRead(ShaderStages::COMPUTE))
            .write(out, Access::StorageWrite(ShaderStages::COMPUTE))
            .dispatch(&gi.sample, Dispatch::Threads([count, 1, 1]), move |ctx| {
                Some(SamplePush {
                    frame,
                    probes: ctx.address(probes),
                    points,
                    out: ctx.address(out),
                    count,
                    _pad: 0,
                })
            });
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_valid_grid(grid: ProbeGrid, max_probes: u32) {
        let cap = max_probes.clamp(8, MAX_PROBES);
        for axis in 0..3 {
            assert!(grid.counts[axis] >= 2, "counts={:?}", grid.counts);
            assert!(grid.origin[axis].is_finite(), "origin={}", grid.origin);
            assert!(
                grid.spacing[axis].is_finite() && grid.spacing[axis] > 0.0,
                "spacing={}",
                grid.spacing
            );
        }
        let [x, y, z] = grid.counts;
        let total = u64::from(x) * u64::from(y) * u64::from(z);
        assert!(total <= u64::from(cap), "total={total} cap={cap}");
        assert!(u64::from(x) * u64::from(y) * u64::from(MOMENTS_TILE) <= u64::from(MAX_ATLAS));
        assert!(u64::from(z) * u64::from(MOMENTS_TILE) <= u64::from(MAX_ATLAS));
        assert_eq!(grid.probe_count() as u64, total);
    }

    #[test]
    fn probe_grid_covering_handles_extreme_extents_and_tiny_spacing_without_overflow() {
        let huge = ProbeGrid::covering(Vec3::ZERO, Vec3::splat(1e6), 1e-3, 16_384);
        assert_valid_grid(huge, 16_384);

        let maxed = ProbeGrid::covering(Vec3::splat(-1e6), Vec3::splat(1e6), 1e-6, MAX_PROBES);
        assert_valid_grid(maxed, MAX_PROBES);

        let extreme = ProbeGrid::covering(
            Vec3::splat(-f32::MAX),
            Vec3::splat(f32::MAX),
            1e-9,
            u32::MAX,
        );
        assert_valid_grid(extreme, u32::MAX);

        let elongated = ProbeGrid::covering(Vec3::ZERO, Vec3::new(1e7, 2.0, 2.0), 1e-3, MAX_PROBES);
        assert_valid_grid(elongated, MAX_PROBES);
    }

    #[test]
    fn probe_grid_covering_sanitizes_non_finite_and_degenerate_inputs() {
        for (min, max, spacing, cap) in [
            (Vec3::splat(f32::NAN), Vec3::splat(10.0), 1.0, 1000),
            (Vec3::ZERO, Vec3::splat(f32::INFINITY), 0.5, 1000),
            (Vec3::ZERO, Vec3::splat(10.0), f32::NAN, 1000),
            (Vec3::ZERO, Vec3::splat(10.0), -2.0, 1000),
            (Vec3::ZERO, Vec3::splat(10.0), 0.0, 1000),
            (Vec3::ZERO, Vec3::splat(10.0), f32::INFINITY, 1000),
            (Vec3::splat(5.0), Vec3::splat(-5.0), 1.0, 4),
        ] {
            assert_valid_grid(ProbeGrid::covering(min, max, spacing, cap), cap);
        }
    }
}
