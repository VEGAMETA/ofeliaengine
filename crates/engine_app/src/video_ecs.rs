//! ECS video playback (`VideoSource`, ADR 0100, E14.6b): binds `.webm` assets to 3D
//! materials (via per-entity private material instances), 2D [`crate::Sprite`]s, or
//! post-tonemap / pre-UI [`VideoTarget::Fullscreen`] quads, manages dynamic audio routing
//! and save/load position restoration, and exposes zero-allocation runtime state for the
//! Luau `video.*` API.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

use engine_audio::BusId;
use engine_core::math::Vec2;
use engine_ecs::{Entity, QueryState, World, reflect_component};
use engine_reflect::Reflect;
use engine_render::gpu_scene::GpuScene;
use engine_render::material::{MaterialDesc, MaterialId, MaterialTable, TextureRef};
use engine_render::texture_pool::{TextureFormat, TextureId, TextureLevels, TexturePool};
use engine_render2d::{Canvas, Quad};
use engine_rhi::{Allocator, Bindless, Device};
use engine_runtime::{MeshRenderer, Runtime};
use engine_scene::{AssetId, AssetRef};
use engine_video::player::{PreparedVideo, VideoDecoderKind, VideoDesc};

use crate::assets::{Assets, model_part_entity};
use crate::sound::Sound;
use crate::videos::{MaterialSlot, VideoId, VideoLoadStatus, Videos};

/// Default memory budget (64 MiB of RGBA8 poster textures) for the shared Edit-mode
/// poster-frame cache (ADR 0100, E14.6c).
pub const DEFAULT_POSTER_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// Where a [`VideoSource`] displays its decoded frames (ADR 0100, E14.6b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum VideoTarget {
    /// Replaces the entity's material `base_color_texture` on a private material clone.
    MaterialBaseColor = 0,
    /// Replaces the entity's material `emissive_texture` on a private material clone
    /// (default; glows in the scene).
    #[default]
    MaterialEmissive = 1,
    /// Displays the video frame on the entity's 2D [`crate::Sprite`].
    Sprite = 2,
    /// Displays the video full screen after post-processing and before game UI, fitted
    /// according to [`VideoSource::fit`].
    Fullscreen = 3,
}

/// Aspect-ratio fitting mode for [`VideoTarget::Fullscreen`] videos (ADR 0100, E14.6b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[repr(u8)]
pub enum VideoFit {
    /// Fits the entire video inside the viewport with black letterbox/pillarbox bars.
    #[default]
    Contain = 0,
    /// Fills the entire viewport while preserving aspect ratio, cropping excess edges.
    Cover = 1,
    /// Stretches the video to fill the entire viewport.
    Stretch = 2,
}

/// High-level playback and loading status of a [`VideoSource`] entity (ADR 0100, E14.6b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoStatus {
    /// Entity has no [`VideoSource`] or its `video` reference is empty.
    #[default]
    Empty,
    /// Asynchronous file preparation or initial GPU resource creation is in progress.
    Loading,
    /// Loaded and ready on the GPU, not yet started (`playing == false` at open).
    Ready,
    /// Actively playing.
    Playing,
    /// Paused mid-playback.
    Paused,
    /// Reached the end of a non-looping clip and stopped.
    Ended,
    /// File read, WebM/AV1 parsing, or decoder initialization failed.
    Failed,
}

impl VideoStatus {
    /// Stable status string returned by Luau `video.status(entity)`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "Empty",
            Self::Loading => "Loading",
            Self::Ready => "Ready",
            Self::Playing => "Playing",
            Self::Paused => "Paused",
            Self::Ended => "Ended",
            Self::Failed => "Failed",
        }
    }
}

/// Plays a `.webm` AV1 video on an entity's material, 2D sprite, or full screen
/// (ADR 0100, E14.6b).
///
/// Reflected and saved automatically; [`Self::position`] is written back every frame while
/// simulating so game saves resume where playback left off (unless [`Self::restart_on_load`]
/// is `true`).
#[derive(Debug, Clone, PartialEq, Reflect)]
pub struct VideoSource {
    /// The `.webm` video asset to play.
    pub video: AssetRef,
    /// Where frames are displayed (material base color/emissive, 2D sprite, or fullscreen).
    pub target: VideoTarget,
    /// Aspect-ratio fitting mode used when [`Self::target`] is [`VideoTarget::Fullscreen`].
    pub fit: VideoFit,
    /// Material primitive slot index (`0` for the entity's `Model.material`, `1..` for
    /// `MaterialSlots`) when [`Self::target`] targets a material.
    pub material_slot: u32,
    /// Whether the video is playing (`false` pauses; setting `true` after end restarts).
    pub playing: bool,
    /// Whether playback loops back to `0.0` at the end.
    pub looping: bool,
    /// Playback speed multiplier (`0.0625..=16.0`), also scaling audio pitch.
    #[reflect(min = 0.0625, max = 16.0, step = 0.05)]
    pub speed: f32,
    /// Whether the clip's Opus audio track plays through the engine mixer.
    pub sound: bool,
    /// Mixer bus name (`"music"` by default; unknown names fall back to `"master"`).
    #[reflect(hint = "bus")]
    pub bus: String,
    /// Linear audio gain (`1.0` = unity), matching [`crate::AudioSource::volume`].
    #[reflect(min = 0.0, max = 4.0, step = 0.05)]
    pub volume: f32,
    /// Playback position in seconds (updated each frame for saves; editing seeks there).
    #[reflect(min = 0.0, step = 0.1)]
    pub position: f64,
    /// When `true`, loading a save restarts this video from `0.0` instead of [`Self::position`].
    pub restart_on_load: bool,
}

reflect_component!(VideoSource);

impl Default for VideoSource {
    fn default() -> Self {
        Self {
            video: AssetRef::NONE,
            target: VideoTarget::MaterialEmissive,
            fit: VideoFit::Contain,
            material_slot: 0,
            playing: true,
            looping: false,
            speed: 1.0,
            sound: true,
            bus: String::from("music"),
            volume: 1.0,
            position: 0.0,
            restart_on_load: false,
        }
    }
}

impl VideoSource {
    /// Creates a [`VideoSource`] targeting `MaterialEmissive`, playing on the `"music"` bus.
    pub fn new(video: AssetRef) -> Self {
        Self {
            video,
            ..Self::default()
        }
    }

    /// Sets [`Self::target`].
    pub fn with_target(mut self, target: VideoTarget) -> Self {
        self.target = target;
        self
    }

    /// Sets [`Self::fit`] for [`VideoTarget::Fullscreen`].
    pub fn with_fit(mut self, fit: VideoFit) -> Self {
        self.fit = fit;
        self
    }

    /// Sets [`Self::material_slot`].
    pub fn with_material_slot(mut self, slot: u32) -> Self {
        self.material_slot = slot;
        self
    }

    /// Enables looping.
    pub fn looped(mut self) -> Self {
        self.looping = true;
        self
    }

    /// Starts paused (`VideoStatus::Ready` until played).
    pub fn paused(mut self) -> Self {
        self.playing = false;
        self
    }

    /// Disables audio playback.
    pub fn muted(mut self) -> Self {
        self.sound = false;
        self
    }

    /// Sets the mixer bus name.
    pub fn on_bus(mut self, bus: &str) -> Self {
        bus.clone_into(&mut self.bus);
        self
    }

    /// Sets the linear audio gain.
    pub fn at_volume(mut self, volume: f32) -> Self {
        self.volume = volume;
        self
    }
}

/// Command issued from Luau (`video.play`, `video.pause`, `video.seek`) for an entity.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum VideoCommand {
    Play,
    Pause,
    Seek(f64),
}

/// Read-only runtime diagnostics for a [`VideoSource`] entity (editor inspector & tests,
/// ADR 0100, E14.6c). Borrows from the world's [`VideoBridge`] with zero allocations.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoDiagnostics<'a> {
    /// Current playback/loading status.
    pub status: VideoStatus,
    /// Active decoder backend (`Gpu` or `Software`) while playing, `None` in Edit mode.
    pub decoder_kind: Option<VideoDecoderKind>,
    /// Reason software decoding is active, when known.
    pub fallback_reason: Option<&'a str>,
    /// Error message when `status == VideoStatus::Failed`.
    pub error: Option<&'a str>,
    /// Current playback (or poster) time in seconds.
    pub time: f64,
    /// Clip duration in seconds (`0.0` before metadata is known).
    pub duration: f64,
    /// Display pixel dimensions (`[width, height]`), once known.
    pub size: Option<[u32; 2]>,
    /// Whether the clip contains an Opus audio track.
    pub has_audio: bool,
}

impl Default for VideoDiagnostics<'_> {
    fn default() -> Self {
        Self {
            status: VideoStatus::Empty,
            decoder_kind: None,
            fallback_reason: None,
            error: None,
            time: 0.0,
            duration: 0.0,
            size: None,
            has_audio: false,
        }
    }
}

/// Per-entity live video state exposed to Luau scripts and editor diagnostics.
#[derive(Debug, Clone)]
pub(crate) struct VideoEntitySnapshot {
    pub(crate) generation: u32,
    pub(crate) status: VideoStatus,
    pub(crate) is_playing: bool,
    pub(crate) has_ended: bool,
    pub(crate) time: f64,
    pub(crate) duration: f64,
    pub(crate) size: Option<[u32; 2]>,
    pub(crate) has_audio: bool,
    pub(crate) error: Option<String>,
    pub(crate) decoder_kind: Option<VideoDecoderKind>,
    pub(crate) fallback_reason: Option<String>,
}

/// World resource bridging [`SceneVideos`] with Luau `video.*` calls without allocations in
/// steady state (ADR 0100, E14.6b).
#[derive(Debug, Default)]
pub(crate) struct VideoBridge {
    snapshots: Vec<Option<VideoEntitySnapshot>>,
    pending: Vec<(Entity, VideoCommand)>,
}

impl VideoBridge {
    pub(crate) fn push_command(&mut self, entity: Entity, cmd: VideoCommand) {
        self.pending.push((entity, cmd));
    }

    pub(crate) fn snapshot(&self, entity: Entity) -> Option<&VideoEntitySnapshot> {
        self.snapshots
            .get(entity.index() as usize)?
            .as_ref()
            .filter(|s| s.generation == entity.generation())
    }

    #[allow(clippy::too_many_arguments)]
    fn set_snapshot(
        &mut self,
        entity: Entity,
        status: VideoStatus,
        is_playing: bool,
        has_ended: bool,
        time: f64,
        duration: f64,
        size: Option<[u32; 2]>,
        has_audio: bool,
        error: Option<&str>,
        decoder_kind: Option<VideoDecoderKind>,
        fallback_reason: Option<&str>,
    ) {
        let idx = entity.index() as usize;
        if idx >= self.snapshots.len() {
            self.snapshots.resize_with(idx + 1, || None);
        }
        if let Some(slot) = self.snapshots[idx].as_mut()
            && slot.generation == entity.generation()
        {
            slot.status = status;
            slot.is_playing = is_playing;
            slot.has_ended = has_ended;
            slot.time = time;
            slot.duration = duration;
            slot.size = size;
            slot.has_audio = has_audio;
            slot.decoder_kind = decoder_kind;
            if slot.error.as_deref() != error {
                slot.error = error.map(str::to_owned);
            }
            if slot.fallback_reason.as_deref() != fallback_reason {
                slot.fallback_reason = fallback_reason.map(str::to_owned);
            }
            return;
        }
        self.snapshots[idx] = Some(VideoEntitySnapshot {
            generation: entity.generation(),
            status,
            is_playing,
            has_ended,
            time,
            duration,
            size,
            has_audio,
            error: error.map(str::to_owned),
            decoder_kind,
            fallback_reason: fallback_reason.map(str::to_owned),
        });
    }

    fn clear_snapshot(&mut self, entity: Entity) {
        if let Some(slot) = self.snapshots.get_mut(entity.index() as usize)
            && slot
                .as_ref()
                .is_some_and(|s| s.generation == entity.generation())
        {
            *slot = None;
        }
    }

    fn clear_all(&mut self) {
        for slot in &mut self.snapshots {
            *slot = None;
        }
        self.pending.clear();
    }
}

/// Key for the shared Edit-mode poster-frame cache (ADR 0100, E14.6c): keyed by video
/// asset, hot-reload revision, and quantized millisecond position so multiple screens
/// showing the same clip at the same authored time share one decoded poster texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PosterKey {
    pub(crate) asset: AssetId,
    pub(crate) revision: u64,
    pub(crate) position_ms: u64,
}

impl PosterKey {
    pub(crate) fn new(asset: AssetId, revision: u64, position_seconds: f64) -> Self {
        let ms = if position_seconds.is_finite() && position_seconds > 0.0 {
            (position_seconds * 1000.0).round() as u64
        } else {
            0
        };
        Self {
            asset,
            revision,
            position_ms: ms,
        }
    }
}

struct PosterJob {
    key: PosterKey,
    path: PathBuf,
    prepared: Option<Arc<PreparedVideo>>,
}

struct PosterDecoded {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    duration: f64,
    has_audio: bool,
}

struct PosterDone {
    key: PosterKey,
    result: Result<PosterDecoded, String>,
}

struct PosterWorker {
    tx: Option<mpsc::Sender<PosterJob>>,
    rx: mpsc::Receiver<PosterDone>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl PosterWorker {
    fn start() -> Result<Self, String> {
        let (job_tx, job_rx) = mpsc::channel::<PosterJob>();
        let (done_tx, done_rx) = mpsc::channel::<PosterDone>();
        let handle = std::thread::Builder::new()
            .name(String::from("ofelia-video-poster"))
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    let result = decode_poster_job(job.path, job.prepared, job.key.position_ms);
                    if done_tx
                        .send(PosterDone {
                            key: job.key,
                            result,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .map_err(|e| format!("failed to start video poster worker: {e}"))?;
        Ok(Self {
            tx: Some(job_tx),
            rx: done_rx,
            handle: Some(handle),
        })
    }

    fn submit(&self, job: PosterJob) -> Result<(), String> {
        self.tx
            .as_ref()
            .ok_or_else(|| String::from("video poster worker stopped"))?
            .send(job)
            .map_err(|_| String::from("video poster worker disconnected"))
    }
}

impl Drop for PosterWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn decode_poster_job(
    path: PathBuf,
    prepared: Option<Arc<PreparedVideo>>,
    position_ms: u64,
) -> Result<PosterDecoded, String> {
    let prep = match prepared {
        Some(p) => p,
        None => {
            let bytes: Arc<[u8]> = std::fs::read(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .into();
            Arc::new(PreparedVideo::prepare(bytes).map_err(|e| e.to_string())?)
        }
    };
    let time_s = position_ms as f64 * 1e-3;
    let (width, height, rgba) = prep.decode_poster_rgba(time_s).map_err(|e| e.to_string())?;
    Ok(PosterDecoded {
        width,
        height,
        rgba,
        duration: prep.duration(),
        has_audio: prep.has_audio(),
    })
}

struct PosterEntry {
    texture: Option<TextureId>,
    size: [u32; 2],
    bytes: usize,
    duration: f64,
    has_audio: bool,
    error: Option<String>,
    last_used: u64,
}

/// Shared Edit-mode poster-frame cache (ADR 0100, E14.6c): decodes poster frames on a
/// lazy background thread, deduplicates concurrent requests, uploads RGBA8 sRGB textures
/// into [`TexturePool`], and bounds VRAM/RAM usage with LRU eviction.
pub(crate) struct PosterCache {
    worker: Option<PosterWorker>,
    entries: HashMap<PosterKey, PosterEntry>,
    // Last frame requesting each pending key. Discard obsolete results before upload.
    in_flight: HashMap<PosterKey, u64>,
    total_bytes: usize,
    max_bytes: usize,
}

impl PosterCache {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            worker: None,
            entries: HashMap::new(),
            in_flight: HashMap::new(),
            total_bytes: 0,
            max_bytes: max_bytes.max(1),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    pub(crate) fn set_budget(
        &mut self,
        max_bytes: usize,
        textures: &mut TexturePool,
        bindless: &Bindless,
        frame: u64,
    ) {
        self.max_bytes = max_bytes.max(1);
        self.evict_over_budget(textures, bindless, frame);
    }

    /// Touches a cached poster (0 allocations) or queues a background decode once per key.
    fn request_or_touch(
        &mut self,
        key: PosterKey,
        asset_ref: AssetRef,
        assets: &Assets,
        videos: &mut Videos,
        frame: u64,
    ) {
        if let Some(entry) = self.entries.get_mut(&key) {
            entry.last_used = frame;
            return;
        }
        if let Some(last) = self.in_flight.get_mut(&key) {
            *last = frame;
            return;
        }
        // Limit outstanding RGBA buffers and retained clips even during rapid edits.
        // A visible key waiting for capacity retries next frame.
        if self.in_flight.len() >= 4 {
            return;
        }
        let Some(rel) = assets.paths().get(asset_ref) else {
            self.entries.insert(
                key,
                PosterEntry {
                    texture: None,
                    size: [0, 0],
                    bytes: 0,
                    duration: 0.0,
                    has_audio: false,
                    error: Some(format!("unknown video asset id {}", asset_ref.file)),
                    last_used: frame,
                },
            );
            return;
        };
        let rel_path = rel.split('#').next().unwrap_or(rel);
        let full_path = assets.root().join(rel_path);
        let prepared = videos.cached_prepared(key.asset, key.revision, frame);
        if self.worker.is_none() {
            match PosterWorker::start() {
                Ok(w) => self.worker = Some(w),
                Err(why) => {
                    self.entries.insert(
                        key,
                        PosterEntry {
                            texture: None,
                            size: [0, 0],
                            bytes: 0,
                            duration: 0.0,
                            has_audio: false,
                            error: Some(why),
                            last_used: frame,
                        },
                    );
                    return;
                }
            }
        }
        if let Some(worker) = &self.worker {
            match worker.submit(PosterJob {
                key,
                path: full_path,
                prepared,
            }) {
                Ok(()) => {
                    self.in_flight.insert(key, frame);
                }
                Err(why) => {
                    self.entries.insert(
                        key,
                        PosterEntry {
                            texture: None,
                            size: [0, 0],
                            bytes: 0,
                            duration: 0.0,
                            has_audio: false,
                            error: Some(why),
                            last_used: frame,
                        },
                    );
                }
            }
        }
    }

    /// Drains finished background poster decodes and uploads them into `textures`.
    fn poll_uploads(
        &mut self,
        device: &Device,
        allocator: &mut Allocator,
        textures: &mut TexturePool,
        bindless: &Bindless,
        frame: u64,
    ) {
        let Some(worker) = &self.worker else {
            return;
        };
        while let Ok(done) = worker.rx.try_recv() {
            if self.in_flight.remove(&done.key) != Some(frame) {
                continue;
            }
            if let Some(old) = self.entries.remove(&done.key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                if let Some(tid) = old.texture {
                    textures.remove(tid, frame, bindless);
                }
            }
            match done.result {
                Ok(decoded) => {
                    let bytes = decoded.rgba.len();
                    let levels = TextureLevels {
                        width: decoded.width,
                        height: decoded.height,
                        format: TextureFormat::Rgba8Srgb,
                        levels: vec![decoded.rgba],
                    };
                    match textures.add(device, allocator, levels) {
                        Ok(tex_id) => {
                            self.total_bytes = self.total_bytes.saturating_add(bytes);
                            self.entries.insert(
                                done.key,
                                PosterEntry {
                                    texture: Some(tex_id),
                                    size: [decoded.width, decoded.height],
                                    bytes,
                                    duration: decoded.duration,
                                    has_audio: decoded.has_audio,
                                    error: None,
                                    last_used: frame,
                                },
                            );
                        }
                        Err(e) => {
                            self.entries.insert(
                                done.key,
                                PosterEntry {
                                    texture: None,
                                    size: [decoded.width, decoded.height],
                                    bytes: 0,
                                    duration: decoded.duration,
                                    has_audio: decoded.has_audio,
                                    error: Some(format!("poster texture upload failed: {e}")),
                                    last_used: frame,
                                },
                            );
                        }
                    }
                }
                Err(why) => {
                    self.entries.insert(
                        done.key,
                        PosterEntry {
                            texture: None,
                            size: [0, 0],
                            bytes: 0,
                            duration: 0.0,
                            has_audio: false,
                            error: Some(why),
                            last_used: frame,
                        },
                    );
                }
            }
        }
    }

    fn evict_over_budget(&mut self, textures: &mut TexturePool, bindless: &Bindless, frame: u64) {
        while self.total_bytes > self.max_bytes {
            let victim = self
                .entries
                .iter()
                .filter(|(_, e)| e.bytes > 0 && e.last_used < frame)
                .min_by_key(|(_, e)| e.last_used)
                .map(|(&k, _)| k);
            let Some(key) = victim else {
                break;
            };
            if let Some(old) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
                if let Some(tid) = old.texture {
                    textures.remove(tid, frame, bindless);
                }
            }
        }
    }

    fn get(&self, key: PosterKey) -> Option<&PosterEntry> {
        self.entries.get(&key)
    }

    /// Removes all cached poster textures from `textures` (called on `Player::drop`).
    pub(crate) fn clear(&mut self, textures: &mut TexturePool, bindless: &Bindless, frame: u64) {
        for (_, entry) in self.entries.drain() {
            if let Some(tid) = entry.texture {
                textures.remove(tid, frame, bindless);
            }
        }
        self.in_flight.clear();
        self.total_bytes = 0;
    }
}

/// Private per-entity material binding for `MaterialBaseColor` / `MaterialEmissive`.
struct MaterialBinding {
    target_entity: Entity,
    material_slot: u32,
    slot_kind: MaterialSlot,
    base_material: MaterialId,
    base_desc: MaterialDesc,
    private_material: MaterialId,
    bound_texture: Option<TextureId>,
}

/// Per-entity tracked state owned by [`SceneVideos`].
struct EntityVideo {
    entity: Entity,
    asset: AssetRef,
    asset_revision: u64,
    video_id: Option<VideoId>,
    poster_key: Option<PosterKey>,
    error: Option<String>,
    target: VideoTarget,
    fit: VideoFit,
    material_slot: u32,
    last_playing: bool,
    last_looping: bool,
    last_speed: f32,
    last_sound: bool,
    last_bus: String,
    last_volume: f32,
    last_position: f64,
    started_once: bool,
    was_ended: bool,
    /// Cached `(bindless_texture_index, [width, height])` once at least one frame is written.
    ready_texture: Option<(u32, [u32; 2])>,
    binding: Option<MaterialBinding>,
    stamp: u32,
}

/// Synchronizes ECS [`VideoSource`] components with [`Videos`], per-entity private
/// materials, 2D sprites, fullscreen quads, audio routing, saves, Edit-mode poster frames,
/// and Luau scripts.
pub(crate) struct SceneVideos {
    // None until Play and after Stop. Pausing an existing run keeps its decoders.
    run: Option<RunState>,
    sources: QueryState<(Entity, &'static mut VideoSource)>,
    slots: Vec<Option<EntityVideo>>,
    /// Shared Edit-mode poster-frame cache keyed by `(asset, revision, position_ms)`.
    posters: PosterCache,
    /// Private materials retired on close/remove/material change, freed once the last
    /// frame referencing them has finished on the GPU.
    retired_materials: Vec<(MaterialId, u64)>,
    /// Unknown bus names already logged once.
    warned_buses: HashSet<String>,
    /// Reusable command buffer drained from [`VideoBridge`] (0 steady-state allocs).
    commands: Vec<(Entity, VideoCommand)>,
    /// Reusable 2D canvas for [`VideoTarget::Fullscreen`] (0 steady-state allocs).
    fullscreen_canvas: Canvas,
    /// Per-frame stamp for detecting removed components and despawned entities.
    stamp: u32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RunState {
    Running,
    Paused,
}

impl SceneVideos {
    pub(crate) fn new(world: &mut World) -> Self {
        if world.resource::<VideoBridge>().is_none() {
            world.insert_resource(VideoBridge::default());
        }
        Self {
            run: None,
            sources: QueryState::new(world),
            slots: Vec::new(),
            posters: PosterCache::new(DEFAULT_POSTER_CACHE_BYTES),
            retired_materials: Vec::new(),
            warned_buses: HashSet::new(),
            commands: Vec::new(),
            fullscreen_canvas: Canvas::new(),
            stamp: 0,
        }
    }

    pub(crate) fn poster_cache_entries(&self) -> usize {
        self.posters.len()
    }

    pub(crate) fn set_poster_cache_budget(
        &mut self,
        max_bytes: usize,
        textures: &mut TexturePool,
        bindless: &Bindless,
        frame: u64,
    ) {
        self.posters
            .set_budget(max_bytes, textures, bindless, frame);
    }

    pub(crate) fn clear_posters(
        &mut self,
        textures: &mut TexturePool,
        bindless: &Bindless,
        frame: u64,
    ) {
        self.posters.clear(textures, bindless, frame);
    }

    /// Reclaims private materials whose frames have completed on the GPU.
    fn reclaim_materials(
        retired: &mut Vec<(MaterialId, u64)>,
        materials: &mut MaterialTable,
        frame: u64,
        in_flight: usize,
    ) {
        let completed = frame.saturating_sub(in_flight as u64);
        let mut i = 0;
        while i < retired.len() {
            if retired[i].1 <= completed {
                let (mat, _) = retired.swap_remove(i);
                materials.remove(mat);
            } else {
                i += 1;
            }
        }
    }

    /// Restores the entity's original shared material and queues the private clone for
    /// deferred removal respecting GPU frames-in-flight.
    fn detach_binding(
        binding: MaterialBinding,
        runtime: &mut Runtime,
        scene: &mut GpuScene,
        retired: &mut Vec<(MaterialId, u64)>,
        frame: u64,
    ) {
        let inst = runtime.extract().instance(binding.target_entity);
        if let Some(mr) = runtime.world.get_mut::<MeshRenderer>(binding.target_entity)
            && mr.material == binding.private_material
        {
            mr.material = binding.base_material;
            if let Some(inst) = inst {
                scene.set_material(inst, binding.base_material);
            }
        }
        retired.push((binding.private_material, frame));
    }

    /// Resolves `bus_name` in `sound`, falling back to `BusId::MASTER` with a one-time
    /// warning diagnostic when unknown.
    fn resolve_bus(sound: &Sound, warned: &mut HashSet<String>, bus_name: &str) -> BusId {
        if bus_name.is_empty() || bus_name == "master" {
            return BusId::MASTER;
        }
        if let Some(id) = sound.bus_id(bus_name) {
            return id;
        }
        if !warned.contains(bus_name) {
            warned.insert(bus_name.to_owned());
            log::warn!(
                target: "engine_app::video",
                "VideoSource: unknown audio bus `{bus_name}`, falling back to `master`"
            );
        }
        BusId::MASTER
    }

    /// Flushes live playback clocks into [`VideoSource::position`] right before a save is
    /// captured (ADR 0104, E14.6b).
    pub(crate) fn before_save(&mut self, world: &mut World, videos: &Videos) {
        for slot in self.slots.iter_mut().flatten() {
            let Some(vid) = slot.video_id else {
                continue;
            };
            if let Some(t) = videos.time(vid)
                && let Some(source) = world.get_mut::<VideoSource>(slot.entity)
            {
                source.position = t;
                slot.last_position = t;
            }
        }
    }

    /// Resets scene video runtime bindings after loading a save (ADR 0104, E14.6b):
    /// closes old players, restores/retires private materials, and resets `position = 0.0`
    /// on any [`VideoSource`] with `restart_on_load == true`.
    pub(crate) fn after_load(
        &mut self,
        runtime: &mut Runtime,
        videos: &mut Videos,
        scene: &mut GpuScene,
        frame: u64,
    ) {
        self.clear_live(runtime, videos, scene, frame);
        self.sources.for_each(&mut runtime.world, |(_, source)| {
            if source.restart_on_load {
                source.position = 0.0;
            }
        });
    }

    /// Closes all scene video players and detaches all private material bindings
    /// (called on Play -> Stop / `Player::end_run` and save restore).
    pub(crate) fn clear_live(
        &mut self,
        runtime: &mut Runtime,
        videos: &mut Videos,
        scene: &mut GpuScene,
        frame: u64,
    ) {
        self.run = None;
        for slot in self.slots.iter_mut().filter_map(Option::take) {
            if let Some(vid) = slot.video_id {
                videos.close(vid);
            }
            if let Some(binding) = slot.binding {
                Self::detach_binding(binding, runtime, scene, &mut self.retired_materials, frame);
            }
        }
        if let Some(bridge) = runtime.world.resource_mut::<VideoBridge>() {
            bridge.clear_all();
        }
        self.commands.clear();
    }

    /// Synchronizes all [`VideoSource`] components before [`Videos::update`] runs:
    /// opens/reloads assets (in Play mode) or requests shared cached poster frames (in Edit
    /// mode, with sound OFF and 0 live players), drains Luau commands, applies live
    /// audio/playback parameter changes without restarting decoders, and cleans up
    /// removed/despawned entities.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_before_update(
        &mut self,
        runtime: &mut Runtime,
        assets: &Assets,
        videos: &mut Videos,
        sound: &Sound,
        device: &Device,
        allocator: &mut Allocator,
        textures: &mut TexturePool,
        bindless: &Bindless,
        materials: &mut MaterialTable,
        scene: &mut GpuScene,
        frame: u64,
        in_flight: usize,
        simulating: bool,
    ) {
        Self::reclaim_materials(&mut self.retired_materials, materials, frame, in_flight);
        if runtime.world.resource::<VideoBridge>().is_none() {
            runtime.world.insert_resource(VideoBridge::default());
        }
        self.commands.clear();
        if let Some(bridge) = runtime.world.resource_mut::<VideoBridge>()
            && !bridge.pending.is_empty()
        {
            self.commands.append(&mut bridge.pending);
        }

        self.stamp = self.stamp.wrapping_add(1).max(1);
        let stamp = self.stamp;

        let resuming = simulating && self.run == Some(RunState::Paused);
        if simulating {
            self.run = Some(RunState::Running);
        } else if self.run.is_some() {
            self.run = Some(RunState::Paused);
        }
        // Only Edit mode uses posters. A paused game keeps the current picture.
        if self.run.is_none() {
            let Self {
                sources,
                slots,
                posters,
                retired_materials,
                ..
            } = self;
            sources.for_each(&mut runtime.world, |(entity, source)| {
                let idx = entity.index() as usize;
                if idx >= slots.len() {
                    slots.resize_with(idx + 1, || None);
                }
                if let Some(existing) = slots[idx].as_ref()
                    && existing.entity != entity
                    && let Some(old) = slots[idx].take()
                {
                    if let Some(vid) = old.video_id {
                        videos.close(vid);
                    }
                    if let Some(binding) = old.binding {
                        retired_materials.push((binding.private_material, frame));
                    }
                }

                let current_rev = if source.video.is_none() {
                    0
                } else {
                    videos.asset_revision(source.video.file)
                };
                let poster_key = (!source.video.is_none())
                    .then(|| PosterKey::new(source.video.file, current_rev, source.position));
                if let Some(key) = poster_key {
                    posters.request_or_touch(key, source.video, assets, videos, frame);
                }

                if let Some(slot) = slots[idx].as_mut() {
                    if let Some(vid) = slot.video_id.take() {
                        videos.close(vid);
                    }
                    slot.stamp = stamp;
                    slot.asset = source.video;
                    slot.asset_revision = current_rev;
                    slot.poster_key = poster_key;
                    slot.target = source.target;
                    slot.fit = source.fit;
                    slot.material_slot = source.material_slot;
                    slot.last_position = source.position;
                    slot.error = None;
                } else {
                    slots[idx] = Some(EntityVideo {
                        entity,
                        asset: source.video,
                        asset_revision: current_rev,
                        video_id: None,
                        poster_key,
                        error: None,
                        target: source.target,
                        fit: source.fit,
                        material_slot: source.material_slot,
                        last_playing: source.playing,
                        last_looping: source.looping,
                        last_speed: source.speed,
                        last_sound: source.sound,
                        last_bus: String::new(),
                        last_volume: source.volume,
                        last_position: source.position,
                        started_once: false,
                        was_ended: false,
                        ready_texture: None,
                        binding: None,
                        stamp,
                    });
                }
            });
            // All visible posters are pinned now, including those sharing a texture.
            posters.poll_uploads(device, allocator, textures, bindless, frame);
            posters.evict_over_budget(textures, bindless, frame);
            for entry in slots.iter_mut() {
                let stale = entry.as_ref().is_some_and(|s| s.stamp != stamp);
                if !stale {
                    continue;
                }
                let Some(old) = entry.take() else {
                    continue;
                };
                if let Some(vid) = old.video_id {
                    videos.close(vid);
                }
                if let Some(binding) = old.binding {
                    Self::detach_binding(binding, runtime, scene, retired_materials, frame);
                }
                if let Some(bridge) = runtime.world.resource_mut::<VideoBridge>() {
                    bridge.clear_snapshot(old.entity);
                }
            }
            return;
        }

        let Self {
            sources,
            slots,
            retired_materials,
            posters,
            warned_buses,
            commands,
            ..
        } = self;

        // Drain outstanding Edit work even during a long Play session.
        posters.poll_uploads(device, allocator, textures, bindless, frame);
        posters.evict_over_budget(textures, bindless, frame);

        // First pass: walk every live entity with `VideoSource`.
        sources.for_each(&mut runtime.world, |(entity, source)| {
            let idx = entity.index() as usize;
            if idx >= slots.len() {
                slots.resize_with(idx + 1, || None);
            }
            // Detect reused entity slot (different generation) and clean up stale player.
            if let Some(existing) = slots[idx].as_ref()
                && existing.entity != entity
                && let Some(old) = slots[idx].take()
            {
                if let Some(vid) = old.video_id {
                    videos.close(vid);
                }
                if let Some(binding) = old.binding {
                    // Old entity is dead; only retire its private material.
                    retired_materials.push((binding.private_material, frame));
                }
            }

            let bus_id = Self::resolve_bus(sound, warned_buses, &source.bus);
            let current_rev = if source.video.is_none() {
                0
            } else {
                videos.asset_revision(source.video.file)
            };

            let need_reopen = match slots[idx].as_ref() {
                None => true,
                Some(slot) => {
                    slot.asset != source.video
                        || slot.asset_revision != current_rev
                        || (slot.video_id.is_none()
                            && !source.video.is_none()
                            && slot.error.is_none())
                }
            };

            if need_reopen {
                let preserved_binding = slots[idx].take().and_then(|old| {
                    if let Some(vid) = old.video_id {
                        videos.close(vid);
                    }
                    old.binding
                });
                let (video_id, error) = open_for_source(source, assets, videos, bus_id);
                let mut last_bus = String::new();
                last_bus.push_str(&source.bus);
                slots[idx] = Some(EntityVideo {
                    entity,
                    asset: source.video,
                    asset_revision: current_rev,
                    video_id,
                    poster_key: None,
                    error,
                    target: source.target,
                    fit: source.fit,
                    material_slot: source.material_slot,
                    last_playing: source.playing,
                    last_looping: source.looping,
                    last_speed: source.speed,
                    last_sound: source.sound,
                    last_bus,
                    last_volume: source.volume,
                    last_position: source.position,
                    started_once: source.playing && video_id.is_some(),
                    was_ended: false,
                    ready_texture: None,
                    binding: preserved_binding,
                    stamp,
                });
            } else if let Some(slot) = slots[idx].as_mut() {
                slot.stamp = stamp;
                slot.target = source.target;
                slot.fit = source.fit;
                slot.material_slot = source.material_slot;

                if let Some(vid) = slot.video_id {
                    // Reflect component edits into `Videos` without restarting decoding.
                    if source.looping != slot.last_looping {
                        videos.set_looping(vid, source.looping);
                        slot.last_looping = source.looping;
                    }
                    if (source.speed - slot.last_speed).abs() > f32::EPSILON {
                        videos.set_speed(vid, f64::from(source.speed));
                        slot.last_speed = source.speed;
                    }
                    if source.sound != slot.last_sound {
                        videos.set_sound_enabled(vid, source.sound);
                        slot.last_sound = source.sound;
                    }
                    if source.bus.as_str() != slot.last_bus.as_str() {
                        videos.set_bus(vid, bus_id);
                        slot.last_bus.clear();
                        slot.last_bus.push_str(&source.bus);
                    }
                    if (source.volume - slot.last_volume).abs() > f32::EPSILON {
                        videos.set_gain(vid, source.volume);
                        slot.last_volume = source.volume;
                    }
                    if (source.position - slot.last_position).abs() > 1e-4 {
                        videos.seek(vid, source.position);
                        slot.last_position = source.position;
                    }
                    if source.playing != slot.last_playing {
                        if source.playing {
                            videos.play(vid);
                            slot.started_once = true;
                            slot.was_ended = false;
                        } else {
                            videos.pause(vid);
                        }
                        slot.last_playing = source.playing;
                    }
                }
            }
        });

        // Apply queued Luau commands (play / pause / seek).
        for &(entity, cmd) in commands.iter() {
            let Some(slot) = slots
                .get_mut(entity.index() as usize)
                .and_then(Option::as_mut)
                .filter(|s| s.entity == entity)
            else {
                continue;
            };
            let Some(vid) = slot.video_id else {
                continue;
            };
            match cmd {
                VideoCommand::Play => {
                    videos.play(vid);
                    slot.started_once = true;
                    slot.was_ended = false;
                    slot.last_playing = true;
                    if let Some(src) = runtime.world.get_mut::<VideoSource>(entity) {
                        src.playing = true;
                    }
                }
                VideoCommand::Pause => {
                    videos.pause(vid);
                    slot.last_playing = false;
                    if let Some(src) = runtime.world.get_mut::<VideoSource>(entity) {
                        src.playing = false;
                    }
                }
                VideoCommand::Seek(seconds) => {
                    let t = if seconds.is_finite() {
                        seconds.max(0.0)
                    } else {
                        0.0
                    };
                    videos.seek(vid, t);
                    slot.was_ended = false;
                    slot.last_position = t;
                    if let Some(src) = runtime.world.get_mut::<VideoSource>(entity) {
                        src.position = t;
                    }
                }
            }
        }

        // Second pass: clean up entities that lost `VideoSource` or were despawned.
        for entry in slots.iter_mut() {
            let stale = entry.as_ref().is_some_and(|s| s.stamp != stamp);
            if !stale {
                if let Some(slot) = entry
                    && let Some(vid) = slot.video_id
                {
                    if !simulating {
                        videos.pause(vid);
                    } else if resuming && slot.last_playing {
                        videos.play(vid);
                    }
                }
                continue;
            }
            let Some(old) = entry.take() else {
                continue;
            };
            if let Some(vid) = old.video_id {
                videos.close(vid);
            }
            if let Some(binding) = old.binding {
                Self::detach_binding(binding, runtime, scene, retired_materials, frame);
            }
            if let Some(bridge) = runtime.world.resource_mut::<VideoBridge>() {
                bridge.clear_snapshot(old.entity);
            }
        }
    }

    /// Runs right after [`Videos::update`]: binds/updates per-entity private materials
    /// (live video frames in Play mode or cached poster frames in Edit mode), writes back
    /// playback positions into [`VideoSource`] for saves, and refreshes [`VideoBridge`]
    /// snapshots for Luau scripts and editor diagnostics.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn sync_after_update(
        &mut self,
        runtime: &mut Runtime,
        videos: &Videos,
        textures: &TexturePool,
        materials: &mut MaterialTable,
        scene: &mut GpuScene,
        frame: u64,
    ) {
        let live = self.run.is_some();
        let Self {
            slots,
            posters,
            retired_materials,
            ..
        } = self;

        for slot in slots.iter_mut().flatten() {
            // 1. Update per-entity private material binding for MaterialBaseColor / MaterialEmissive.
            let wanted_slot = match slot.target {
                VideoTarget::MaterialBaseColor => Some(MaterialSlot::BaseColor),
                VideoTarget::MaterialEmissive => Some(MaterialSlot::Emissive),
                VideoTarget::Sprite | VideoTarget::Fullscreen => None,
            };
            let active_tex = if live {
                slot.video_id.and_then(|vid| videos.texture(vid))
            } else {
                slot.poster_key
                    .and_then(|k| posters.get(k))
                    .and_then(|e| e.texture)
            };
            match (wanted_slot, active_tex) {
                (Some(slot_kind), Some(tex_id)) => {
                    let target_entity =
                        model_part_entity(&runtime.world, slot.entity, slot.material_slot);
                    // Detach if target entity, slot index, or BaseColor/Emissive changed.
                    let mismatch = slot.binding.as_ref().is_some_and(|b| {
                        Some(b.target_entity) != target_entity
                            || b.material_slot != slot.material_slot
                            || b.slot_kind != slot_kind
                    });
                    if mismatch && let Some(old) = slot.binding.take() {
                        Self::detach_binding(old, runtime, scene, retired_materials, frame);
                    }
                    if let Some(target_entity) = target_entity
                        && let Some(mr) = runtime.world.get::<MeshRenderer>(target_entity).copied()
                    {
                        // If the entity's material changed externally (e.g., Model.material
                        // edited or reloaded), retire our old private clone and re-clone.
                        if let Some(b) = slot.binding.as_ref()
                            && mr.material != b.private_material
                            && let Some(old) = slot.binding.take()
                        {
                            retired_materials.push((old.private_material, frame));
                        }
                        if let Some(b) = slot.binding.as_mut() {
                            let latest_base = materials
                                .get(b.base_material)
                                .copied()
                                .unwrap_or(b.base_desc);
                            if latest_base != b.base_desc || b.bound_texture != Some(tex_id) {
                                b.base_desc = latest_base;
                                b.bound_texture = Some(tex_id);
                                let desc = apply_video_texture(latest_base, slot_kind, tex_id);
                                materials.set(b.private_material, desc);
                            }
                        } else {
                            let base_material = mr.material;
                            let base_desc =
                                materials.get(base_material).copied().unwrap_or_default();
                            let desc = apply_video_texture(base_desc, slot_kind, tex_id);
                            let private_material = materials.add(desc);
                            let inst = runtime.extract().instance(target_entity);
                            if let Some(mr_mut) =
                                runtime.world.get_mut::<MeshRenderer>(target_entity)
                            {
                                mr_mut.material = private_material;
                            }
                            if let Some(inst) = inst {
                                scene.set_material(inst, private_material);
                            }
                            slot.binding = Some(MaterialBinding {
                                target_entity,
                                material_slot: slot.material_slot,
                                slot_kind,
                                base_material,
                                base_desc,
                                private_material,
                                bound_texture: Some(tex_id),
                            });
                        }
                    }
                }
                _ => {
                    if let Some(old) = slot.binding.take() {
                        Self::detach_binding(old, runtime, scene, retired_materials, frame);
                    }
                }
            }

            // 2. Sync live clock / ended state (Play) or poster state (Edit) to `VideoBridge`.
            if !live {
                let (status, duration, size, has_audio, err, ready) = match slot.poster_key {
                    None => (VideoStatus::Empty, 0.0, None, false, None, None),
                    Some(key) => match posters.get(key) {
                        Some(entry) if entry.error.is_some() => (
                            VideoStatus::Failed,
                            entry.duration,
                            (entry.size[0] > 0 && entry.size[1] > 0).then_some(entry.size),
                            entry.has_audio,
                            entry.error.as_deref(),
                            None,
                        ),
                        Some(entry) => {
                            // In Edit mode, show poster on 2D Sprites, never cover the editor
                            // viewport with `VideoTarget::Fullscreen`.
                            let ready = if slot.target == VideoTarget::Sprite {
                                entry
                                    .texture
                                    .and_then(|tid| textures.index(tid))
                                    .map(|idx| (idx, entry.size))
                            } else {
                                None
                            };
                            (
                                VideoStatus::Ready,
                                entry.duration,
                                Some(entry.size),
                                entry.has_audio,
                                None,
                                ready,
                            )
                        }
                        None => (VideoStatus::Loading, 0.0, None, false, None, None),
                    },
                };
                slot.ready_texture = ready;
                if let Some(bridge) = runtime.world.resource_mut::<VideoBridge>() {
                    bridge.set_snapshot(
                        slot.entity,
                        status,
                        false,
                        false,
                        slot.last_position,
                        duration,
                        size,
                        has_audio,
                        err,
                        None,
                        None,
                    );
                }
                continue;
            }

            let (
                status,
                is_playing,
                has_ended,
                time,
                duration,
                size,
                has_audio,
                err,
                decoder_kind,
                fallback_reason,
            ) = match slot.video_id {
                None => {
                    if let Some(err) = slot.error.as_deref() {
                        (
                            VideoStatus::Failed,
                            false,
                            false,
                            0.0,
                            0.0,
                            None,
                            false,
                            Some(err),
                            None,
                            None,
                        )
                    } else {
                        (
                            VideoStatus::Empty,
                            false,
                            false,
                            0.0,
                            0.0,
                            None,
                            false,
                            None,
                            None,
                            None,
                        )
                    }
                }
                Some(vid) => {
                    let load_status = videos.status(vid);
                    let dur = videos.duration(vid).unwrap_or(0.0);
                    let t = videos.time(vid).unwrap_or(slot.last_position);
                    let playing = videos.is_playing(vid);
                    let ended = videos.has_ended(vid);
                    let dk = videos.decoder_kind(vid);
                    let fb = videos.fallback_reason(vid);
                    let sz = videos.size(vid);
                    let audio = videos.prepared(vid).is_some_and(|p| p.has_audio());
                    match load_status {
                        None => (
                            VideoStatus::Empty,
                            false,
                            false,
                            0.0,
                            0.0,
                            None,
                            false,
                            None,
                            None,
                            None,
                        ),
                        Some(VideoLoadStatus::Loading) => (
                            VideoStatus::Loading,
                            false,
                            false,
                            slot.last_position,
                            dur,
                            sz,
                            audio,
                            None,
                            None,
                            None,
                        ),
                        Some(VideoLoadStatus::Failed) => (
                            VideoStatus::Failed,
                            false,
                            false,
                            t,
                            dur,
                            sz,
                            audio,
                            videos.error(vid),
                            None,
                            None,
                        ),
                        Some(VideoLoadStatus::Open) => {
                            if playing {
                                slot.started_once = true;
                            }
                            if ended && !slot.was_ended {
                                slot.was_ended = true;
                                slot.last_playing = false;
                                if let Some(src) = runtime.world.get_mut::<VideoSource>(slot.entity)
                                {
                                    src.playing = false;
                                }
                            } else if !ended {
                                slot.was_ended = false;
                            }
                            // Write back live clock for save games without fighting user seeks.
                            if let Some(src) = runtime.world.get_mut::<VideoSource>(slot.entity) {
                                src.position = t;
                                slot.last_position = t;
                            }
                            let status = if ended {
                                VideoStatus::Ended
                            } else if playing {
                                VideoStatus::Playing
                            } else if slot.started_once {
                                VideoStatus::Paused
                            } else {
                                VideoStatus::Ready
                            };
                            (status, playing, ended, t, dur, sz, audio, None, dk, fb)
                        }
                    }
                }
            };
            slot.ready_texture = slot.video_id.and_then(|vid| {
                let index = videos.texture_index(vid)?;
                let size = videos.size(vid)?;
                Some((index, size))
            });
            if let Some(bridge) = runtime.world.resource_mut::<VideoBridge>() {
                bridge.set_snapshot(
                    slot.entity,
                    status,
                    is_playing,
                    has_ended,
                    time,
                    duration,
                    size,
                    has_audio,
                    err,
                    decoder_kind,
                    fallback_reason,
                );
            }
        }
    }

    /// Returns `(bindless_texture_index, [width, height])` when `entity` has an active
    /// [`VideoTarget::Sprite`] video with at least one converted frame (O(1), zero allocs).
    pub(crate) fn sprite_video(&self, entity: Entity) -> Option<(u32, [u32; 2])> {
        self.slots
            .get(entity.index() as usize)?
            .as_ref()
            .filter(|s| s.entity == entity && s.target == VideoTarget::Sprite)?
            .ready_texture
    }

    /// Returns whether any active [`VideoTarget::Fullscreen`] video has a frame ready.
    pub(crate) fn has_fullscreen(&self) -> bool {
        self.slots
            .iter()
            .flatten()
            .any(|s| s.target == VideoTarget::Fullscreen && s.ready_texture.is_some())
    }

    /// Prepares the reusable 2D canvas drawing the active [`VideoTarget::Fullscreen`] video
    /// (lowest entity index when multiple exist) into `rect = [x, y, width, height]`,
    /// after post-processing and before game UI. Returns `true` when ready to draw.
    pub(crate) fn prepare_fullscreen(&mut self, rect: [f32; 4]) -> bool {
        let Some((index, size, fit)) = self.slots.iter().flatten().find_map(|slot| {
            if slot.target != VideoTarget::Fullscreen {
                return None;
            }
            let (index, size) = slot.ready_texture?;
            Some((index, size, slot.fit))
        }) else {
            return false;
        };
        let [rx, ry, rw, rh] = rect;
        if rw <= 0.0 || rh <= 0.0 {
            return false;
        }
        let layout = fullscreen_quad_layout(rect, size, fit);
        self.fullscreen_canvas.clear();
        if layout.letterbox {
            self.fullscreen_canvas.draw(
                &Quad::rect(Vec2::new(rx + rw * 0.5, ry + rh * 0.5), Vec2::new(rw, rh))
                    .color([0.0, 0.0, 0.0, 1.0].into()),
            );
        }
        let mut quad = Quad::sprite(
            index,
            Vec2::new(layout.center[0], layout.center[1]),
            Vec2::new(layout.size[0], layout.size[1]),
        );
        quad.uv = layout.uv;
        self.fullscreen_canvas.draw(&quad);
        self.fullscreen_canvas.prepare();
        true
    }

    /// Shared reference to the prepared fullscreen video canvas.
    pub(crate) fn fullscreen_canvas(&self) -> &Canvas {
        &self.fullscreen_canvas
    }

    /// Returns the runtime [`VideoId`] of `entity`, if open or loading.
    pub(crate) fn video_id_of(&self, entity: Entity) -> Option<VideoId> {
        self.slots
            .get(entity.index() as usize)?
            .as_ref()
            .filter(|s| s.entity == entity)?
            .video_id
    }

    /// Returns the live status snapshot of `entity` (for editor inspector / diagnostics).
    pub(crate) fn status_of(&self, world: &World, entity: Entity) -> VideoStatus {
        self.diagnostics_of(world, entity).status
    }

    /// Returns read-only diagnostics for `entity` from [`VideoBridge`] (0 allocations).
    pub(crate) fn diagnostics_of<'a>(
        &self,
        world: &'a World,
        entity: Entity,
    ) -> VideoDiagnostics<'a> {
        if let Some(snap) = world
            .resource::<VideoBridge>()
            .and_then(|b| b.snapshot(entity))
        {
            return VideoDiagnostics {
                status: snap.status,
                decoder_kind: snap.decoder_kind,
                fallback_reason: snap.fallback_reason.as_deref(),
                error: snap.error.as_deref(),
                time: snap.time,
                duration: snap.duration,
                size: snap.size,
                has_audio: snap.has_audio,
            };
        }
        match world.get::<VideoSource>(entity) {
            Some(src) if !src.video.is_none() => VideoDiagnostics {
                status: VideoStatus::Loading,
                time: src.position,
                ..VideoDiagnostics::default()
            },
            _ => VideoDiagnostics::default(),
        }
    }

    /// Returns the cached asset id if `entity` is actively bound.
    #[allow(dead_code)]
    pub(crate) fn asset_of(&self, entity: Entity) -> Option<AssetId> {
        let slot = self
            .slots
            .get(entity.index() as usize)?
            .as_ref()
            .filter(|s| s.entity == entity)?;
        (!slot.asset.is_none()).then_some(slot.asset.file)
    }
}

/// Applies `tex_id` to `base` on `slot`, ensuring `MaterialEmissive` glows with unity
/// factor when the original material had zero emission.
fn apply_video_texture(
    mut base: MaterialDesc,
    slot: MaterialSlot,
    tex_id: TextureId,
) -> MaterialDesc {
    let shown = Some(TextureRef::new(tex_id));
    match slot {
        MaterialSlot::BaseColor => base.base_color_texture = shown,
        MaterialSlot::Emissive => {
            base.emissive_texture = shown;
            if base.emissive == [0.0, 0.0, 0.0] {
                base.emissive = [1.0, 1.0, 1.0];
            }
        }
    }
    base
}

/// Opens a [`VideoId`] for `source` through [`Videos::open_asset`] and queues initial
/// speed / position controls.
fn open_for_source(
    source: &VideoSource,
    assets: &Assets,
    videos: &mut Videos,
    bus: BusId,
) -> (Option<VideoId>, Option<String>) {
    if source.video.is_none() {
        return (None, None);
    }
    let Some(rel) = assets.paths().get(source.video) else {
        return (
            None,
            Some(format!("unknown video asset id {}", source.video.file)),
        );
    };
    let rel_path = rel.split('#').next().unwrap_or(rel);
    let full_path = assets.root().join(rel_path);
    let rev = videos.asset_revision(source.video.file);
    let desc = VideoDesc {
        autoplay: source.playing,
        looping: source.looping,
        sound: source.sound,
        bus,
        gain: source.volume.max(0.0),
        ..VideoDesc::default()
    };
    let id = videos.open_asset(source.video.file, full_path, rev, desc);
    if (source.speed - 1.0).abs() > f32::EPSILON {
        videos.set_speed(id, f64::from(source.speed));
    }
    if source.position > 0.0 && source.position.is_finite() {
        videos.seek(id, source.position);
    }
    (Some(id), None)
}

/// Computed screen-space layout for a [`VideoTarget::Fullscreen`] quad.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct FullscreenLayout {
    pub(crate) center: [f32; 2],
    pub(crate) size: [f32; 2],
    pub(crate) uv: [f32; 4],
    pub(crate) letterbox: bool,
}

/// Computes the screen-space center, size, UVs, and whether black letterbox bars are
/// needed for drawing a video of pixel size `video_size` inside `rect = [x, y, w, h]`.
pub(crate) fn fullscreen_quad_layout(
    rect: [f32; 4],
    video_size: [u32; 2],
    fit: VideoFit,
) -> FullscreenLayout {
    let [rx, ry, rw, rh] = rect;
    let center = [rx + rw * 0.5, ry + rh * 0.5];
    let vw = video_size[0].max(1) as f32;
    let vh = video_size[1].max(1) as f32;
    let video_aspect = vw / vh;
    let view_aspect = rw / rh.max(1e-6);

    match fit {
        VideoFit::Stretch => FullscreenLayout {
            center,
            size: [rw, rh],
            uv: [0.0, 0.0, 1.0, 1.0],
            letterbox: false,
        },
        VideoFit::Contain => {
            let (w, h) = if video_aspect > view_aspect {
                (rw, rw / video_aspect)
            } else {
                (rh * video_aspect, rh)
            };
            FullscreenLayout {
                center,
                size: [w, h],
                uv: [0.0, 0.0, 1.0, 1.0],
                letterbox: true,
            }
        }
        VideoFit::Cover => {
            let uv = if video_aspect > view_aspect {
                let visible_u = (view_aspect / video_aspect).clamp(0.0, 1.0);
                let margin = (1.0 - visible_u) * 0.5;
                [margin, 0.0, 1.0 - margin, 1.0]
            } else {
                let visible_v = (video_aspect / view_aspect).clamp(0.0, 1.0);
                let margin = (1.0 - visible_v) * 0.5;
                [0.0, margin, 1.0, 1.0 - margin]
            };
            FullscreenLayout {
                center,
                size: [rw, rh],
                uv,
                letterbox: false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_source_defaults_match_spec() {
        let s = VideoSource::default();
        assert!(s.video.is_none());
        assert_eq!(s.target, VideoTarget::MaterialEmissive);
        assert_eq!(s.fit, VideoFit::Contain);
        assert_eq!(s.material_slot, 0);
        assert!(s.playing);
        assert!(!s.looping);
        assert!((s.speed - 1.0).abs() < 1e-6);
        assert!(s.sound);
        assert_eq!(s.bus, "music");
        assert!((s.volume - 1.0).abs() < 1e-6);
        assert!((s.position - 0.0).abs() < 1e-9);
        assert!(!s.restart_on_load);
    }

    #[test]
    fn fullscreen_layout_preserves_aspect_for_contain_cover_and_stretch() {
        // 16:9 video in 4:3 viewport (320x240):
        let contain =
            fullscreen_quad_layout([0.0, 0.0, 320.0, 240.0], [1920, 1080], VideoFit::Contain);
        assert!(contain.letterbox);
        assert!((contain.size[0] - 320.0).abs() < 1e-3);
        assert!((contain.size[1] - 180.0).abs() < 1e-3);
        assert_eq!(contain.uv, [0.0, 0.0, 1.0, 1.0]);

        let cover = fullscreen_quad_layout([0.0, 0.0, 320.0, 240.0], [1920, 1080], VideoFit::Cover);
        assert!(!cover.letterbox);
        assert_eq!(cover.size, [320.0, 240.0]);
        // Visible width fraction = (4/3)/(16/9) = 0.75 -> u in [0.125, 0.875]
        assert!((cover.uv[0] - 0.125).abs() < 1e-4);
        assert!((cover.uv[2] - 0.875).abs() < 1e-4);
        assert_eq!(cover.uv[1], 0.0);
        assert_eq!(cover.uv[3], 1.0);

        let stretch =
            fullscreen_quad_layout([10.0, 20.0, 320.0, 240.0], [1920, 1080], VideoFit::Stretch);
        assert!(!stretch.letterbox);
        assert_eq!(stretch.center, [170.0, 140.0]);
        assert_eq!(stretch.size, [320.0, 240.0]);
        assert_eq!(stretch.uv, [0.0, 0.0, 1.0, 1.0]);

        // 9:16 portrait video in 16:9 viewport:
        let pillar =
            fullscreen_quad_layout([0.0, 0.0, 1600.0, 900.0], [1080, 1920], VideoFit::Contain);
        assert!(pillar.letterbox);
        assert!((pillar.size[1] - 900.0).abs() < 1e-3);
        assert!((pillar.size[0] - 506.25).abs() < 1e-2);
    }
}
