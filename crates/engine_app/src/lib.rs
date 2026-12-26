//! The player (ADR 0099): what a game's executable owns, so that a game is a few hooks.
//!
//! [`Player::new`] starts everything a game needs, overlapping what does not depend on
//! each other:
//! - **the process** (CLAUDE.md §5): power throttling off, the frame thread under MMCSS
//!   "Games" and on performance cores where the CPU has two kinds;
//! - **the window and its swapchain**: borderless full screen by default, the swapchain
//!   stating that the driver must not take the monitor for itself (ADR 0099: NVIDIA then
//!   flips it, 7.9 against 9.3 ms to the screen), a window fit into the work area,
//!   exclusive full screen, or none (offscreen: each frame drawn into an image that
//!   [`Player::capture`] reads back, for tests and benchmarks);
//! - **the device and latency control**: Reflex, Anti-Lag 2 or the engine's own limiter
//!   (ADR 0023), frame generation (FSR's or DLSS's, ADR 0091);
//! - **the pipeline cache** in `%LOCALAPPDATA%\<title>\` (ADR 0055) and the warm-up
//!   thread (ADR 0079);
//! - **the scene and the renderer**: the pack streamed within the GPU memory budget (ADR
//!   0076), its instances as entities in the world; the frame renderer with the device
//!   class's `RenderDefaults` applied whole;
//! - **the runtime** (ADR 0064): the world, the fixed-step simulation, extraction into
//!   the GPU scene.
//!
//! [`Player::frame`] runs one frame in the order that keeps input latency low (latency
//! control's wait, the frame slot, the swapchain image, input, the ticks, presentation,
//! animation, streaming, rendering, presenting), calling the [`Game`]'s hooks.
//!
//! Lights are components on entities (`engine_runtime::{PointLight, SpotLight, Sun}`);
//! skinned meshes too (`engine_runtime::SkinnedMesh`): the game sets their skinning
//! matrices in [`Game::animate`] (`Skinning::set_palette`), the player places them.
//! Reflection probes and the global illumination volume as well
//! (`engine_runtime::{ReflectionProbe, GiVolume}`): the player makes the probe set, the
//! volume and the scene its rays trace with their first entities, and mirrors them every
//! frame; screen-space reflections are a setting.
//!
//! Videos (ADR 0100) are opened by the game with [`Videos::open`] (in [`Setup`] or any
//! frame's [`FrameParts`]) and shown in materials ([`Videos::show_in`]) or UI sprites
//! ([`Videos::texture_index`]); their sound plays through the player's mixer.
//!
//! Sound (ADR 0105) is components too: an [`AudioSource`] plays a sound file as it is
//! (music, the UI), an [`AudioSource3D`] at its entity in the world; an [`AudioListener`]
//! hears (the main camera without one). Saves keep where every sound was. With the game's
//! physics ([`Game::acoustics`]), walls muffle 3D sounds and the room around the listener
//! answers them; a [`ReverbZone`] gives a place its own reverb. Sounds come from a folder
//! while developing (a changed file heard at once) and a sound pack in a release
//! ([`SoundFiles`]). The world's [`Mixer`] sets the buses' volumes.
//!
//! Text (ADR 0102): the game's localizer is a resource of the world
//! (`world.resource::<Localizer>()`), made from [`PlayerSettings::text`] in the locale of
//! the player's languages; a `loc/` folder ([`TextSource::Folder`]) is kept live, an edit
//! showing in the running game.
//!
//! Networking (ADR 0106): with [`PlayerSettings::network`] the player runs the session the
//! game asks for through the world's [`Network`] resource: hosting, it runs the server around
//! the game's ticks; joined, the client runs the ticks (its predictions); offline, nothing.
//!
//! Physics (ADR 0101) is the game's: a [`ScenePhysics`] it owns gets the pack's bodies with
//! [`Player::load_physics`] (level geometry static, props moving the scene's instances) and
//! is stepped from [`Game::tick`]. A game without physics loads none of the pack's colliders.
//!
//! Crash reports are the game's `main`'s to set up (`engine_crash`): its monitor process
//! runs the same executable.

mod assets;
pub mod bake;
mod blockout;
mod clip_events;
pub mod dap;
mod entry;
mod field_clips;
mod game;
mod graphs;
pub mod input_user;
mod joints;
mod joints2d;
mod lights2d;
mod loading;
mod nav_debug;
mod net;
mod overlay;
mod physics;
mod physics2d;
mod player;
pub mod prelude;
mod previews;
mod process;
pub mod project_settings;
pub mod random;
mod report;
mod saves;
mod script_debug;
mod script_physics2d;
mod script_require;
pub mod script_types;
mod script_views;
pub mod scripts;
mod settings;
mod skins;
mod sound;
mod sprites;
mod text;
pub mod tilemap;
mod video_ecs;
mod videos;

pub use assets::{
    Alpha, Assets, ColliderState, MaterialFile, MaterialSlots, Model, ModelCollider, builtin,
};
pub use blockout::{
    BakedBrush, Blockout, Brush, BrushGroup, BrushOp, BrushPlane, BrushShape, grid_png,
};
/// Networking's replication (ADR 0074): the schema, `Replicated`, lag compensation.
pub use engine_net as netcode;
pub use engine_physics2d::Physics2dStats;
pub use engine_platform::display::DisplayInfo;
pub use engine_render::color_vision::{ColorVision, ColorVisionMode, Deficiency};
pub use engine_render::lighting_debug::LightingDebugMode;
pub use engine_render::post::{OutputLevels, ToneCurve};
pub use engine_render::postfx::BloomSettings;
pub use engine_rhi::OutputColor;
pub use engine_runtime::{
    AutoExposureOverride, PostAutoExposure, PostBloom, PostDof, PostGrading, PostOverride,
    PostProcess, PostViewportOverrides, ToneCurveOverride,
};
/// Saves (ADR 0104): everything a game's own saves need (`capture`, `write_save`,
/// `read_save`, `apply_with`).
pub use engine_save as save;
/// Saves' types a game's hooks take (ADR 0104).
pub use engine_save::{
    ApplyOptions, CaptureOptions, Encoding, LoadReport, LoadedSave, SaveHeader, SaveImage, SceneId,
    SlotInfo, Transient,
};
/// The file beside a foreign asset (ADR 0108), and the project's asset database.
pub use engine_scene::{AssetDatabase, AssetMeta};
pub use entry::{Start, run};
pub use field_clips::{ClipField, ClipFields, KeptField, TrackCurve, euler_near, key_value};
pub use game::{FrameParts, Game, PlayFrom, SceneParts};
pub use joints::{Joint, JointDiagnostic, JointKind, JointTarget};
pub use joints2d::{Joint2d, JointKind2d};
pub use lights2d::{Light2d, LightKind2d, Occluder2d, OccluderShape2d, ShadowMode2d};
pub use nav_debug::{
    MAX_NAV_DEBUG_CORNERS, MAX_NAV_DEBUG_ENTRIES, NavDebugEntry, NavDebugKind, NavDebugLog,
};
pub use net::{
    HitCapsule, HostOptions, NetConfig, NetEvent, NetInput, NetState, Network, NetworkPreview,
    PlayerId, Predicted, PreviewGame, PreviewStats, SubTick, To,
};
pub use overlay::{Overlay, OverlayOutput, OverlayPass, OverlayView};
pub use physics::{SceneBodies, ScenePhysics, Trigger, TriggerShape};
pub use physics2d::{
    Body2d, Collider2d, ColliderOutline2d, ColliderShape2d, Motion2d, ScenePhysics2d,
    SensorEvent2d, SensorEvents2d,
};
pub use player::{
    AppError, LightingStatus, MAX_UI_CANVASES, Player, Presentation, SCOPE_GAME_WINDOW,
    SCOPE_MAIN_VIEW, SCOPE_PREVIEWS, SCOPE_UI_OVERLAY, SceneInfo, Setup, UiLayer,
};
/// Previews the player draws (ADR 0112): an asset's parts alone, read back.
pub use previews::{
    MAX_NODE_TILES, ModelPreview, NODE_COLUMNS, NODE_TILE, NodePreviewRequest, NodePreviews,
    PREVIEW_SIZE, Preview, PreviewRequest,
};
pub use report::{FrameReport, Startup, StartupPipelines};
pub use saves::{Autosave, QUICK_SLOT, SaveSettings, Saves};
pub use settings::{DebuggerSettings, FrameCap, PlayerSettings, Window};
pub use skins::{Rig, RigClip};
pub use sound::{
    AcousticSettings, AudioListener, AudioProfile, AudioSettings, AudioSource, AudioSource3D,
    BusAudioProfile, BusLayout, EffectAudioProfile, EffectLayout, Falloff, MIXER_FILE_EXTENSION,
    MasterLayout, Mixer, MixerFile, PlacedBus, PlayMode, PreviewState, ReverbZone, Room, RoomFrom,
    RoomHeard, RoomLayout, Routes, SendLayout, SnapshotLayout, SnapshotTarget, SoundFiles,
    Waveform, snapshot_target, waveform,
};
pub use sprites::{SORTING_FILE_EXTENSION, SortGroup, SortingFile, SortingLayer, Sprite};
pub use text::TextSource;
pub use tilemap::TileMap;

/// The mixer's built-in effects as files and the editor name them (ADR 0121): each kind,
/// its parameters with their ranges, defaults and units.
pub mod effects {
    pub use engine_audio::dsp::{EFFECTS, EffectInfo, ParamInfo, Unit, effect_info};
}
pub use video_ecs::{
    DEFAULT_POSTER_CACHE_BYTES, VideoDiagnostics, VideoFit, VideoSource, VideoStatus, VideoTarget,
};
pub use videos::{DEFAULT_VIDEO_CACHE_BYTES, MaterialSlot, VideoId, VideoLoadStatus, Videos};
// What opening a video takes and tells (ADR 0100, E14.6a).
pub use engine_video::player::{PreparedVideo, VideoDecoderKind, VideoDesc, VideoEvent};
// What a game formats its text with.
pub use engine_loc::{Args, Diagnostic, Localizer, MessageId, Value, loc};
