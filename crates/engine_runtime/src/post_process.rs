//! Scene post-processing component and deterministic inheritance resolution (E14.5,
//! ADRs 0047, 0048, 0094, 0095, 0097).
//!
//! [`PostProcess`] is a non-`Pod`, `Copy`, reflected ECS component that can live either:
//! - on a dedicated scene entity without a [`crate::Camera`] (**global** post-processing;
//!   deterministic tie-break by lowest [`Entity::index`](engine_ecs::Entity::index) when
//!   duplicates exist), or
//! - on a [`crate::Camera`] entity (**camera override**).
//!
//! Resolution order per frame (zero heap allocations):
//!
//! ```text
//! Engine / Project defaults
//!     → Global PostProcess (entity without Camera)
//!     → [future: spatial PostProcessVolume blending]
//!     → Camera PostProcess (on the active Camera entity)
//!     → Editor viewport overrides (preview toggle, ColorVision::Simulate)
//!     → Resolved ViewSettings
//! ```
//!
//! Each toggleable section carries a three-state mode ([`PostOverride`]: `Inherit`,
//! `Disabled`, `Override`) so a camera can override e.g. Depth of Field while inheriting
//! global Bloom and Color Grading. Exposure responsibility is split with [`crate::Camera`]:
//! Fixed/Auto mode and exposure multiplier / EV compensation live on `Camera`, while
//! histogram and adaptation parameters live on [`PostAutoExposure`].

use engine_core::math::Vec3;
use engine_ecs::reflect_component;
use engine_frame::{BloomSettings, Exposure, ViewSettings};
use engine_reflect::Reflect;
use engine_render::color_vision::ColorVision;
use engine_render::dof::DofSettings;
use engine_render::grading::ColorGrading;
use engine_render::post::ToneCurve;
use engine_render::postfx::ExposureSettings;

/// Three-state override control for toggleable post-processing sections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum PostOverride {
    /// Keep whatever the previous layer resolved.
    #[default]
    Inherit = 0,
    /// Explicitly turn this effect off (overrides an enabled global or default setting).
    Disabled = 1,
    /// Use this layer's parameters.
    Override = 2,
}

/// Two-state override control for auto-exposure histogram & adaptation settings
/// (Fixed vs Auto selection and EV compensation live on [`crate::Camera`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum AutoExposureOverride {
    /// Inherit histogram and adaptation settings from the previous layer.
    #[default]
    Inherit = 0,
    /// Override histogram and adaptation settings with this layer's parameters.
    Override = 1,
}

/// Tone curve selection with inheritance (including explicit [`Self::None`] for linear
/// pass-through).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum ToneCurveOverride {
    /// Inherit the tone curve from the previous layer.
    #[default]
    Inherit = 0,
    /// Gran Turismo (Uchimura) filmic tone curve (ADR 0048).
    Gt = 1,
    /// Khronos PBR Neutral tone curve.
    PbrNeutral = 2,
    /// AgX tone curve (Troy Sobotka).
    Agx = 3,
    /// ACES 1.0 fit.
    Aces = 4,
    /// No tone curve (linear pass-through / clip).
    None = 5,
}

impl ToneCurveOverride {
    /// Converts an explicit override to [`ToneCurve`]; returns `None` for [`Self::Inherit`].
    pub const fn resolve(self) -> Option<ToneCurve> {
        match self {
            Self::Inherit => Option::None,
            Self::Gt => Some(ToneCurve::Gt),
            Self::PbrNeutral => Some(ToneCurve::PbrNeutral),
            Self::Agx => Some(ToneCurve::Agx),
            Self::Aces => Some(ToneCurve::Aces),
            Self::None => Some(ToneCurve::None),
        }
    }

    /// Wraps a [`ToneCurve`] as an explicit override.
    pub const fn from_curve(curve: ToneCurve) -> Self {
        match curve {
            ToneCurve::Gt => Self::Gt,
            ToneCurve::PbrNeutral => Self::PbrNeutral,
            ToneCurve::Agx => Self::Agx,
            ToneCurve::Aces => Self::Aces,
            ToneCurve::None => Self::None,
        }
    }
}

/// Bloom section of [`PostProcess`] (ADR 0047).
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct PostBloom {
    /// Whether this layer inherits, disables, or overrides bloom.
    pub mode: PostOverride,
    /// Mix share of bloom into the HDR image (`0..1`).
    #[reflect(min = 0.0, max = 1.0, step = 0.01)]
    pub intensity: f32,
    /// Scatter weight from lower mip levels (`0..1`).
    #[reflect(min = 0.0, max = 1.0, step = 0.02)]
    pub scatter: f32,
    /// Downsample/upsample mip levels (`1..=8`).
    #[reflect(min = 1, max = 8, step = 1)]
    pub levels: u32,
    /// Use Karis average on the first downsample to suppress specular fireflies.
    pub karis_average: bool,
}

impl Default for PostBloom {
    fn default() -> Self {
        let d = BloomSettings::default();
        Self {
            mode: PostOverride::Inherit,
            intensity: d.intensity,
            scatter: d.scatter,
            levels: d.levels,
            karis_average: d.karis_average,
        }
    }
}

impl PostBloom {
    /// Builds sanitized per-view [`BloomSettings`] from this section's parameters.
    pub fn to_settings(&self) -> BloomSettings {
        BloomSettings {
            intensity: finite_or(self.intensity, 0.04).clamp(0.0, 1.0),
            scatter: finite_or(self.scatter, 0.7).clamp(0.0, 1.0),
            levels: self
                .levels
                .clamp(1, engine_render::postfx::MAX_BLOOM_LEVELS),
            karis_average: self.karis_average,
        }
    }

    /// Resets the bloom parameters to engine defaults while preserving `mode`.
    pub fn reset_params(&mut self) {
        let mode = self.mode;
        *self = Self {
            mode,
            ..Self::default()
        };
    }
}

/// Auto-exposure histogram and adaptation section of [`PostProcess`] (ADR 0047).
///
/// Fixed vs Auto mode and EV compensation live on [`crate::Camera`] (`auto_exposure`,
/// `exposure`) and are never duplicated here.
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct PostAutoExposure {
    /// Whether this layer inherits or overrides auto-exposure histogram/adaptation settings.
    pub mode: AutoExposureOverride,
    /// Minimum adapted exposure in EV.
    #[reflect(min = -16.0, max = 16.0, step = 0.25)]
    pub min_exposure: f32,
    /// Maximum adapted exposure in EV.
    #[reflect(min = -16.0, max = 16.0, step = 0.25)]
    pub max_exposure: f32,
    /// Adaptation speed when brightening (entering dark areas), in EV/s.
    #[reflect(min = 0.05, max = 20.0, step = 0.1)]
    pub speed_up: f32,
    /// Adaptation speed when darkening (entering bright areas), in EV/s.
    #[reflect(min = 0.05, max = 20.0, step = 0.1)]
    pub speed_down: f32,
    /// Lower histogram percentile discarded before averaging (`0..1`).
    #[reflect(min = 0.0, max = 0.99, step = 0.01)]
    pub low_percent: f32,
    /// Upper histogram percentile discarded before averaging (`0..1`).
    #[reflect(min = 0.01, max = 1.0, step = 0.01)]
    pub high_percent: f32,
    /// Minimum log2 luminance bin of the histogram.
    #[reflect(min = -20.0, max = 20.0, step = 0.5)]
    pub min_log_luminance: f32,
    /// Maximum log2 luminance bin of the histogram.
    #[reflect(min = -20.0, max = 20.0, step = 0.5)]
    pub max_log_luminance: f32,
}

impl Default for PostAutoExposure {
    fn default() -> Self {
        let d = ExposureSettings::default();
        Self {
            mode: AutoExposureOverride::Inherit,
            min_exposure: d.min_exposure,
            max_exposure: d.max_exposure,
            speed_up: d.speed_up,
            speed_down: d.speed_down,
            low_percent: d.low_percent,
            high_percent: d.high_percent,
            min_log_luminance: d.min_log_luminance,
            max_log_luminance: d.max_log_luminance,
        }
    }
}

impl PostAutoExposure {
    /// Builds sanitized [`ExposureSettings`], injecting `compensation` from [`crate::Camera::exposure`].
    pub fn to_settings(&self, compensation: f32) -> ExposureSettings {
        let min_exposure = finite_or(self.min_exposure, -10.0).clamp(-20.0, 20.0);
        let max_exposure = finite_or(self.max_exposure, 10.0)
            .clamp(-20.0, 20.0)
            .max(min_exposure);
        let low_percent = finite_or(self.low_percent, 0.1).clamp(0.0, 0.99);
        let high_percent = finite_or(self.high_percent, 0.9)
            .clamp(0.01, 1.0)
            .max((low_percent + 0.01).min(1.0));
        let min_log = finite_or(self.min_log_luminance, -12.0).clamp(-24.0, 24.0);
        let max_log = finite_or(self.max_log_luminance, 12.0)
            .clamp(-24.0, 24.0)
            .max(min_log + 0.5);
        ExposureSettings {
            compensation: finite_or(compensation, 0.0).clamp(-16.0, 16.0),
            low_percent,
            high_percent,
            speed_up: finite_or(self.speed_up, 1.5).clamp(0.01, 100.0),
            speed_down: finite_or(self.speed_down, 3.0).clamp(0.01, 100.0),
            min_exposure,
            max_exposure,
            min_log_luminance: min_log,
            max_log_luminance: max_log,
        }
    }

    /// Resets auto-exposure parameters to engine defaults while preserving `mode`.
    pub fn reset_params(&mut self) {
        let mode = self.mode;
        *self = Self {
            mode,
            ..Self::default()
        };
    }
}

/// Color grading section of [`PostProcess`] (ADR 0094).
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct PostGrading {
    /// Whether this layer inherits, disables (forces neutral), or overrides color grading.
    pub mode: PostOverride,
    /// White balance temperature (`-1` cooler … `+1` warmer).
    #[reflect(min = -1.0, max = 1.0, step = 0.02)]
    pub temperature: f32,
    /// White balance tint (`-1` green … `+1` magenta).
    #[reflect(min = -1.0, max = 1.0, step = 0.02)]
    pub tint: f32,
    /// Contrast around mid-grey in ACEScct (`1` neutral).
    #[reflect(min = 0.0, max = 3.0, step = 0.02)]
    pub contrast: f32,
    /// Vibrance (`1` neutral).
    #[reflect(min = 0.0, max = 3.0, step = 0.02)]
    pub vibrance: f32,
    /// Saturation (`1` neutral, `0` greyscale).
    #[reflect(min = 0.0, max = 3.0, step = 0.02)]
    pub saturation: f32,
    /// Shadow color multiplier (`(1, 1, 1)` neutral).
    #[reflect(hint = "color")]
    pub shadows: Vec3,
    /// Mid-tone color multiplier (`(1, 1, 1)` neutral).
    #[reflect(hint = "color")]
    pub midtones: Vec3,
    /// Highlight color multiplier (`(1, 1, 1)` neutral).
    #[reflect(hint = "color")]
    pub highlights: Vec3,
    /// Tonal range: shadow start luminance.
    #[reflect(min = 0.0, max = 2.0, step = 0.01)]
    pub shadow_start: f32,
    /// Tonal range: shadow end luminance.
    #[reflect(min = 0.0, max = 2.0, step = 0.01)]
    pub shadow_end: f32,
    /// Tonal range: highlight start luminance.
    #[reflect(min = 0.0, max = 4.0, step = 0.01)]
    pub highlight_start: f32,
    /// Tonal range: highlight end luminance.
    #[reflect(min = 0.0, max = 4.0, step = 0.01)]
    pub highlight_end: f32,
    /// ASC CDL slope in ACEScct (`(1, 1, 1)` neutral).
    pub slope: Vec3,
    /// ASC CDL offset in ACEScct (`(0, 0, 0)` neutral).
    pub offset: Vec3,
    /// ASC CDL power in ACEScct (`(1, 1, 1)` neutral).
    pub power: Vec3,
    /// Channel mixer red output weights (`(1, 0, 0)` identity).
    pub mixer_red: Vec3,
    /// Channel mixer green output weights (`(0, 1, 0)` identity).
    pub mixer_green: Vec3,
    /// Channel mixer blue output weights (`(0, 0, 1)` identity).
    pub mixer_blue: Vec3,
}

impl Default for PostGrading {
    fn default() -> Self {
        let d = ColorGrading::default();
        Self {
            mode: PostOverride::Inherit,
            temperature: d.white_balance[0],
            tint: d.white_balance[1],
            contrast: d.contrast,
            vibrance: d.vibrance,
            saturation: d.saturation,
            shadows: Vec3::from_array(d.shadows),
            midtones: Vec3::from_array(d.midtones),
            highlights: Vec3::from_array(d.highlights),
            shadow_start: d.tonal_ranges[0],
            shadow_end: d.tonal_ranges[1],
            highlight_start: d.tonal_ranges[2],
            highlight_end: d.tonal_ranges[3],
            slope: Vec3::from_array(d.slope),
            offset: Vec3::from_array(d.offset),
            power: Vec3::from_array(d.power),
            mixer_red: Vec3::from_array(d.channel_mixer[0]),
            mixer_green: Vec3::from_array(d.channel_mixer[1]),
            mixer_blue: Vec3::from_array(d.channel_mixer[2]),
        }
    }
}

impl PostGrading {
    /// Converts to [`ColorGrading`] for the GPU 48³ LUT pass.
    pub fn to_grading(&self) -> ColorGrading {
        ColorGrading {
            white_balance: [
                finite_or(self.temperature, 0.0).clamp(-1.0, 1.0),
                finite_or(self.tint, 0.0).clamp(-1.0, 1.0),
            ],
            channel_mixer: [
                finite_vec3(self.mixer_red, Vec3::X).to_array(),
                finite_vec3(self.mixer_green, Vec3::Y).to_array(),
                finite_vec3(self.mixer_blue, Vec3::Z).to_array(),
            ],
            shadows: finite_vec3(self.shadows, Vec3::ONE)
                .clamp(Vec3::ZERO, Vec3::splat(4.0))
                .to_array(),
            midtones: finite_vec3(self.midtones, Vec3::ONE)
                .clamp(Vec3::ZERO, Vec3::splat(4.0))
                .to_array(),
            highlights: finite_vec3(self.highlights, Vec3::ONE)
                .clamp(Vec3::ZERO, Vec3::splat(4.0))
                .to_array(),
            tonal_ranges: [
                finite_or(self.shadow_start, 0.0).max(0.0),
                finite_or(self.shadow_end, 0.333).max(0.0),
                finite_or(self.highlight_start, 0.55).max(0.0),
                finite_or(self.highlight_end, 1.0).max(0.0),
            ],
            slope: finite_vec3(self.slope, Vec3::ONE)
                .clamp(Vec3::ZERO, Vec3::splat(4.0))
                .to_array(),
            offset: finite_vec3(self.offset, Vec3::ZERO)
                .clamp(Vec3::splat(-2.0), Vec3::splat(2.0))
                .to_array(),
            power: finite_vec3(self.power, Vec3::ONE)
                .clamp(Vec3::splat(0.05), Vec3::splat(4.0))
                .to_array(),
            contrast: finite_or(self.contrast, 1.0).clamp(0.0, 4.0),
            vibrance: finite_or(self.vibrance, 1.0).clamp(0.0, 4.0),
            saturation: finite_or(self.saturation, 1.0).clamp(0.0, 4.0),
        }
    }

    /// Resets white balance to neutral (`0, 0`).
    pub fn reset_white_balance(&mut self) {
        self.temperature = 0.0;
        self.tint = 0.0;
    }

    /// Resets contrast, vibrance, and saturation to neutral (`1, 1, 1`).
    pub fn reset_basic(&mut self) {
        self.contrast = 1.0;
        self.vibrance = 1.0;
        self.saturation = 1.0;
    }

    /// Resets shadows, mid-tones, highlights, and tonal ranges to DaVinci Resolve defaults.
    pub fn reset_tonal(&mut self) {
        let d = Self::default();
        self.shadows = d.shadows;
        self.midtones = d.midtones;
        self.highlights = d.highlights;
        self.shadow_start = d.shadow_start;
        self.shadow_end = d.shadow_end;
        self.highlight_start = d.highlight_start;
        self.highlight_end = d.highlight_end;
    }

    /// Resets ASC CDL slope, offset, and power to neutral.
    pub fn reset_cdl(&mut self) {
        self.slope = Vec3::ONE;
        self.offset = Vec3::ZERO;
        self.power = Vec3::ONE;
    }

    /// Resets the 3 × 3 channel mixer to identity.
    pub fn reset_channel_mixer(&mut self) {
        self.mixer_red = Vec3::X;
        self.mixer_green = Vec3::Y;
        self.mixer_blue = Vec3::Z;
    }

    /// Resets all grading parameters to neutral while preserving `mode`.
    pub fn reset_params(&mut self) {
        let mode = self.mode;
        *self = Self {
            mode,
            ..Self::default()
        };
    }
}

/// Depth of field section of [`PostProcess`] (ADR 0095).
#[derive(Debug, Clone, Copy, PartialEq, Reflect)]
pub struct PostDof {
    /// Whether this layer inherits, disables, or overrides depth of field.
    pub mode: PostOverride,
    /// Distance to the plane in focus, in meters.
    #[reflect(min = 0.05, max = 1000.0, step = 0.1)]
    pub focus_distance: f32,
    /// Aperture f-number (smaller values widen the blur).
    #[reflect(min = 0.7, max = 32.0, step = 0.1)]
    pub f_number: f32,
    /// Sensor height in meters (`0.024` = 35 mm full frame).
    #[reflect(min = 0.004, max = 0.07, step = 0.001)]
    pub sensor_height: f32,
    /// Maximum blur radius as a fraction of image height (`0.04` ≈ 43 px at 1080p).
    #[reflect(min = 0.002, max = 0.12, step = 0.002)]
    pub max_radius: f32,
    /// Gather ring count (`2..=8`).
    #[reflect(min = 2, max = 8, step = 1)]
    pub rings: u32,
}

impl Default for PostDof {
    fn default() -> Self {
        let d = DofSettings::default();
        Self {
            mode: PostOverride::Inherit,
            focus_distance: d.focus_distance,
            f_number: d.f_number,
            sensor_height: d.sensor_height,
            max_radius: d.max_radius,
            rings: d.rings,
        }
    }
}

impl PostDof {
    /// Builds sanitized [`DofSettings`] from this section's parameters.
    pub fn to_settings(&self) -> DofSettings {
        DofSettings {
            focus_distance: finite_or(self.focus_distance, 5.0).max(0.05),
            f_number: finite_or(self.f_number, 2.8).clamp(0.5, 64.0),
            sensor_height: finite_or(self.sensor_height, 0.024).clamp(0.001, 0.2),
            max_radius: finite_or(self.max_radius, 0.04).clamp(0.001, 0.25),
            rings: self.rings.clamp(1, 8),
        }
    }

    /// Resets DoF parameters to engine defaults while preserving `mode`.
    pub fn reset_params(&mut self) {
        let mode = self.mode;
        *self = Self {
            mode,
            ..Self::default()
        };
    }
}

/// Scene or per-camera post-processing settings (E14.5).
///
/// Put this component on a standalone entity (without [`crate::Camera`]) to define the
/// scene's global post-processing look, or attach it to a [`crate::Camera`] entity to
/// override specific sections for that camera while inheriting the rest.
#[derive(Debug, Clone, Copy, PartialEq, Default, Reflect)]
pub struct PostProcess {
    /// Tone curve selection (or `Inherit`).
    pub tone_curve: ToneCurveOverride,
    /// Bloom override (`Inherit` / `Disabled` / `Override`).
    pub bloom: PostBloom,
    /// Auto-exposure histogram and adaptation override (`Inherit` / `Override`).
    pub auto_exposure: PostAutoExposure,
    /// Color grading override (`Inherit` / `Disabled` / `Override`).
    pub grading: PostGrading,
    /// Depth of field override (`Inherit` / `Disabled` / `Override`).
    pub depth_of_field: PostDof,
}

reflect_component!(PostProcess);

/// Editor-only viewport post-processing overrides, never serialized into `.scene` files.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PostViewportOverrides {
    /// When `false`, global and camera [`PostProcess`] layers are bypassed in the viewport
    /// preview (falling back to engine/project defaults) without mutating the scene.
    pub post_processing_enabled: bool,
    /// Optional editor-only color vision simulation (`ColorVision::Simulate`, ADR 0097).
    pub color_vision: Option<ColorVision>,
}

impl Default for PostViewportOverrides {
    fn default() -> Self {
        Self {
            post_processing_enabled: true,
            color_vision: None,
        }
    }
}

/// Intermediate resolved state during the `defaults → global → camera → viewport` chain.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ResolvedPost {
    pub curve: ToneCurve,
    pub bloom: Option<BloomSettings>,
    pub auto_exposure: PostAutoExposure,
    pub grading: ColorGrading,
    pub depth_of_field: Option<DofSettings>,
}

impl ResolvedPost {
    /// Starts the resolution chain from engine/project defaults (`base`).
    pub(crate) fn from_base(base: &ViewSettings) -> Self {
        let auto_exposure = match base.exposure {
            Exposure::Auto(e) => PostAutoExposure {
                mode: AutoExposureOverride::Override,
                min_exposure: e.min_exposure,
                max_exposure: e.max_exposure,
                speed_up: e.speed_up,
                speed_down: e.speed_down,
                low_percent: e.low_percent,
                high_percent: e.high_percent,
                min_log_luminance: e.min_log_luminance,
                max_log_luminance: e.max_log_luminance,
            },
            Exposure::Fixed(_) => PostAutoExposure::default(),
        };
        Self {
            curve: base.curve,
            bloom: base.bloom,
            auto_exposure,
            grading: base.grading,
            depth_of_field: base.depth_of_field,
        }
    }

    /// Applies one [`PostProcess`] layer on top of the current resolved state.
    pub(crate) fn apply(&mut self, layer: &PostProcess) {
        if let Some(curve) = layer.tone_curve.resolve() {
            self.curve = curve;
        }
        match layer.bloom.mode {
            PostOverride::Inherit => {}
            PostOverride::Disabled => self.bloom = None,
            PostOverride::Override => self.bloom = Some(layer.bloom.to_settings()),
        }
        match layer.auto_exposure.mode {
            AutoExposureOverride::Inherit => {}
            AutoExposureOverride::Override => self.auto_exposure = layer.auto_exposure,
        }
        match layer.grading.mode {
            PostOverride::Inherit => {}
            PostOverride::Disabled => self.grading = ColorGrading::default(),
            PostOverride::Override => self.grading = layer.grading.to_grading(),
        }
        match layer.depth_of_field.mode {
            PostOverride::Inherit => {}
            PostOverride::Disabled => self.depth_of_field = None,
            PostOverride::Override => {
                self.depth_of_field = Some(layer.depth_of_field.to_settings())
            }
        }
    }
}

fn finite_or(v: f32, fallback: f32) -> f32 {
    if v.is_finite() { v } else { fallback }
}

fn finite_vec3(v: Vec3, fallback: Vec3) -> Vec3 {
    Vec3::new(
        finite_or(v.x, fallback.x),
        finite_or(v.y, fallback.y),
        finite_or(v.z, fallback.z),
    )
}
