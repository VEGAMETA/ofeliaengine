//! Videos in the player (ADR 0100, E14.6a): opens AV1 WebM clips from raw bytes or
//! asynchronously by [`AssetId`] / file path, caches shared immutable [`PreparedVideo`]
//! data and frame indices under a bounded memory budget, enforces a shared CPU decoding
//! thread budget (MT-2 / MT-10), controls playback by [`VideoId`], and displays frames in
//! materials ([`Videos::show_in`]) or the UI (a sprite of [`Videos::texture_index`]).
//!
//! Preparation (reading file bytes, building the WebM frame index, and parsing the AV1
//! sequence header) runs on a lazily spawned background worker thread so the render thread
//! only creates GPU resources when ready. Everything the game calls takes effect at the
//! next frame, so it can be called from any hook ([`crate::Setup`], [`crate::FrameParts`]).

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Weak, mpsc};
use std::thread::JoinHandle;

use engine_audio::{Audio, BusId};
use engine_render::graph::FrameGraph;
use engine_render::material::{MaterialDesc, MaterialId, MaterialTable, TextureRef};
use engine_render::texture_pool::{TextureId, TexturePool};
use engine_rhi::{Allocator, Bindless, Device};
use engine_scene::AssetId;
use engine_video::convert::Converter;
use engine_video::player::{
    PreparedVideo, Tick, VideoDecoderKind, VideoDesc, VideoEvent, VideoPlayer,
};

/// Events kept for a video the game does not read ([`Videos::events`]).
const EVENTS_KEPT: usize = 32;

/// Default memory budget for cached prepared video clips (256 MiB).
pub const DEFAULT_VIDEO_CACHE_BYTES: usize = 256 << 20;

/// High-level load state of a [`VideoId`] slot (E14.6a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoLoadStatus {
    /// Background preparation or initial GPU open is in progress.
    Loading,
    /// Open on the GPU (ready, playing, paused, or ended).
    Open,
    /// File read, WebM/AV1 parsing, or decoder initialization failed.
    Failed,
}

/// A video the game opened ([`Videos::open`], [`Videos::open_asset`]). Ids of closed
/// videos are stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoId {
    index: u32,
    generation: u32,
}

/// Which texture of a material shows a video ([`Videos::show_in`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterialSlot {
    /// The base color (lit by the scene).
    BaseColor,
    /// The emission (a screen that glows; its emissive factor scales it).
    Emissive,
}

// Each waiting entry owns one strong reference. A job never keeps itself alive,
// so closing the first screen cannot cancel another screen's preparation.
struct Preparation {
    asset: AssetId,
    revision: u64,
}

struct PrepJob {
    request: Weak<Preparation>,
    path: PathBuf,
}

struct PrepResult {
    request: Weak<Preparation>,
    result: Result<Arc<PreparedVideo>, String>,
}

/// Lazily spawned background worker that reads `.webm` files and runs
/// [`PreparedVideo::prepare`] off the render thread (ADR 0100, E14.6a).
struct PrepWorker {
    tx: Option<mpsc::Sender<PrepJob>>,
    rx: mpsc::Receiver<PrepResult>,
    thread: Option<JoinHandle<()>>,
}

impl PrepWorker {
    fn start() -> Result<Self, String> {
        let (job_tx, job_rx) = mpsc::channel::<PrepJob>();
        let (res_tx, res_rx) = mpsc::channel::<PrepResult>();
        let thread = std::thread::Builder::new()
            .name(String::from("video-prep"))
            .spawn(move || {
                while let Ok(job) = job_rx.recv() {
                    if job.request.strong_count() == 0 {
                        continue;
                    }
                    let result = std::fs::read(&job.path)
                        .map_err(|e| format!("{}: {e}", job.path.display()))
                        .and_then(|bytes| {
                            if job.request.strong_count() == 0 {
                                return Err(String::from("cancelled"));
                            }
                            PreparedVideo::prepare(bytes.into())
                                .map(Arc::new)
                                .map_err(|e| e.to_string())
                        });
                    if job.request.strong_count() == 0 {
                        continue;
                    }
                    let _ = res_tx.send(PrepResult {
                        request: job.request,
                        result,
                    });
                }
            })
            .map_err(|e| format!("video preparation thread failed to start: {e}"))?;
        Ok(Self {
            tx: Some(job_tx),
            rx: res_rx,
            thread: Some(thread),
        })
    }

    fn submit(&self, job: PrepJob) -> Result<(), String> {
        self.tx
            .as_ref()
            .ok_or_else(|| String::from("video preparation worker stopped"))?
            .send(job)
            .map_err(|_| String::from("video preparation worker stopped"))
    }
}

impl Drop for PrepWorker {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct CachedClip {
    revision: u64,
    prepared: Arc<PreparedVideo>,
    bytes: usize,
    last_used: u64,
}

/// Bounded LRU cache of immutable [`PreparedVideo`] clips shared across playback instances,
/// with hot-reload generation tracking (E14.6a).
struct VideoCache {
    entries: HashMap<AssetId, CachedClip>,
    /// Minimum accepted revision per asset (bumped by [`Videos::invalidate_asset`]).
    min_revision: HashMap<AssetId, u64>,
    max_bytes: usize,
    total_bytes: usize,
}

impl VideoCache {
    fn new(max_bytes: usize) -> Self {
        Self {
            entries: HashMap::new(),
            min_revision: HashMap::new(),
            max_bytes,
            total_bytes: 0,
        }
    }

    fn current_revision(&self, asset: AssetId) -> u64 {
        self.min_revision.get(&asset).copied().unwrap_or(0)
    }

    fn invalidate(&mut self, asset: AssetId) -> u64 {
        let next = self
            .min_revision
            .entry(asset)
            .and_modify(|r| *r = r.saturating_add(1))
            .or_insert(1);
        let rev = *next;
        if let Some(old) = self.entries.remove(&asset) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        rev
    }

    fn get(&mut self, asset: AssetId, min_rev: u64, frame: u64) -> Option<Arc<PreparedVideo>> {
        let required = min_rev.max(self.current_revision(asset));
        let entry = self.entries.get_mut(&asset)?;
        if entry.revision < required {
            return None;
        }
        entry.last_used = frame;
        Some(Arc::clone(&entry.prepared))
    }

    fn insert(&mut self, asset: AssetId, revision: u64, prepared: Arc<PreparedVideo>, frame: u64) {
        if asset.is_none() || revision < self.current_revision(asset) {
            return;
        }
        let bytes = prepared.byte_len();
        if let Some(old) = self.entries.remove(&asset) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
        }
        // Single clip larger than the cache budget still plays via its own Arc, but is not
        // retained in the cache once closed.
        if bytes > self.max_bytes {
            return;
        }
        self.evict_for(bytes, Some(asset));
        if self.total_bytes + bytes <= self.max_bytes {
            self.total_bytes += bytes;
            self.entries.insert(
                asset,
                CachedClip {
                    revision,
                    prepared,
                    bytes,
                    last_used: frame,
                },
            );
        }
    }

    fn set_budget(&mut self, max_bytes: usize) {
        self.max_bytes = max_bytes;
        self.evict_for(0, None);
    }

    fn evict_for(&mut self, incoming: usize, keep: Option<AssetId>) {
        while self.total_bytes.saturating_add(incoming) > self.max_bytes {
            // Evict only clips with no active players referencing them (strong_count == 1).
            let victim = self
                .entries
                .iter()
                .filter(|&(&id, clip)| Some(id) != keep && Arc::strong_count(&clip.prepared) == 1)
                .min_by_key(|(_, clip)| clip.last_used)
                .map(|(&id, _)| id);
            let Some(victim) = victim else {
                break;
            };
            if let Some(removed) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

/// What a video is.
enum State {
    /// Raw bytes supplied directly via [`Videos::open`]; prepared & opened on next frame.
    Pending(Arc<[u8]>, VideoDesc),
    /// Background worker is reading the file & preparing its [`PreparedVideo`].
    Loading {
        request: Arc<Preparation>,
        desc: VideoDesc,
    },
    /// [`PreparedVideo`] is ready on the CPU; GPU resources open on the next frame.
    Prepared(Arc<PreparedVideo>, VideoDesc),
    /// Open on the GPU and ready for playback.
    Open(Box<VideoPlayer>),
    /// It could not open or play on.
    Failed(String),
}

/// Controls asked for before the video opened.
#[derive(Default)]
struct Controls {
    playing: Option<bool>,
    seek: Option<f64>,
    looping: Option<bool>,
    speed: Option<f64>,
    gain: Option<f32>,
    bus: Option<BusId>,
    sound: Option<bool>,
}

/// A material showing a video, and what it was before.
struct Binding {
    material: MaterialId,
    original: Option<MaterialDesc>,
}

struct Entry {
    state: State,
    controls: Controls,
    /// Shared prepared clip metadata (kept alive while open so the cache tracks live usage).
    prepared: Option<Arc<PreparedVideo>>,
    /// The pool's texture naming the video's (external), once open.
    texture: Option<TextureId>,
    /// Materials to show it in, not bound yet.
    wanted: Vec<(MaterialId, MaterialSlot)>,
    bindings: Vec<Binding>,
    events: VecDeque<VideoEvent>,
    /// The game closed it.
    closing: bool,
}

struct Slot {
    generation: u32,
    entry: Option<Entry>,
}

/// The game's videos (see the module).
pub struct Videos {
    slots: Vec<Slot>,
    free: Vec<u32>,
    converter: Option<Converter>,
    /// Videos closed or failed, destroyed once the frames that read them have finished
    /// (the last of them beside).
    retired: Vec<(Box<VideoPlayer>, u64)>,
    /// Why the player has no sound, if it has none.
    sound_error: Option<String>,
    /// Background preparation worker (lazily started on first [`Self::open_asset`]).
    prep_worker: Option<PrepWorker>,
    cache: VideoCache,
    /// Shared CPU thread budget across concurrent software (`rav1d`) decoders (MT-2 / MT-10).
    sw_thread_budget: u32,
    last_frame: u64,
}

impl Default for Videos {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Debug for Videos {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Videos")
            .field(
                "open",
                &self.slots.iter().filter(|s| s.entry.is_some()).count(),
            )
            .field("cache_entries", &self.cache.entries.len())
            .field("cache_bytes", &self.cache.total_bytes)
            .field("sw_thread_budget", &self.sw_thread_budget)
            .finish_non_exhaustive()
    }
}

impl Videos {
    /// No videos yet, with default cache budget ([`DEFAULT_VIDEO_CACHE_BYTES`]) and shared
    /// CPU decoding thread budget aligned with MT-10 (`clamp(P / 2, 1, 4)`).
    pub fn new() -> Self {
        Self {
            slots: Vec::new(),
            free: Vec::new(),
            converter: None,
            retired: Vec::new(),
            sound_error: None,
            prep_worker: None,
            cache: VideoCache::new(DEFAULT_VIDEO_CACHE_BYTES),
            sw_thread_budget: (crate::loading::default_background_workers() as u32).max(1),
            last_frame: 0,
        }
    }

    /// Sets the maximum memory footprint in bytes for cached [`PreparedVideo`] clips.
    /// Evicts unreferenced LRU entries immediately if the cache exceeds `max_bytes`.
    pub fn set_cache_budget(&mut self, max_bytes: usize) {
        self.cache.set_budget(max_bytes);
    }

    /// Current cached prepared clip bytes.
    pub fn cache_bytes(&self) -> usize {
        self.cache.total_bytes
    }

    /// Number of clips currently held in the prepared clip cache.
    pub fn cache_entries(&self) -> usize {
        self.cache.entries.len()
    }

    /// Sets the shared CPU decoding thread budget across concurrent `rav1d` software
    /// decoders (minimum 1). This is a target at open time. Each decoder needs at least
    /// one thread, existing decoders retain their settings and explicit requests override it.
    pub fn set_software_thread_budget(&mut self, threads: u32) {
        self.sw_thread_budget = threads.max(1);
    }

    /// Configured shared CPU decoding thread budget across concurrent `rav1d` decoders.
    pub fn software_thread_budget(&self) -> u32 {
        self.sw_thread_budget
    }

    /// Number of currently open players using software (`rav1d`) decoding.
    pub fn active_software_decoders(&self) -> usize {
        self.slots
            .iter()
            .filter_map(|s| s.entry.as_ref())
            .filter(|e| {
                matches!(
                    &e.state,
                    State::Open(p) if p.decoder_kind() == VideoDecoderKind::Software
                )
            })
            .count()
    }

    /// Total `rav1d` worker threads allocated across all currently open software decoders.
    pub fn total_software_threads(&self) -> u32 {
        self.slots
            .iter()
            .filter_map(|s| s.entry.as_ref())
            .filter_map(|e| match &e.state {
                State::Open(p) if p.decoder_kind() == VideoDecoderKind::Software => {
                    Some(p.software_threads())
                }
                _ => None,
            })
            .sum()
    }

    /// Invalidates a cached video asset (for hot reload): bumps its accepted generation,
    /// evicts the cached [`PreparedVideo`], and causes any stale in-flight preparation for
    /// older generations to be discarded.
    pub fn invalidate_asset(&mut self, asset: AssetId) -> u64 {
        let revision = self.cache.invalidate(asset);
        for entry in self.slots.iter_mut().filter_map(|s| s.entry.as_mut()) {
            if let State::Loading { request, .. } = &entry.state
                && request.asset == asset
                && request.revision < revision
            {
                entry.state = State::Failed(String::from("video asset changed during preparation"));
            }
        }
        revision
    }

    /// Current hot-reload revision for `asset`.
    pub fn asset_revision(&self, asset: AssetId) -> u64 {
        self.cache.current_revision(asset)
    }

    fn alloc_slot(&mut self, entry: Entry) -> VideoId {
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                self.slots.push(Slot {
                    generation: 0,
                    entry: None,
                });
                (self.slots.len() - 1) as u32
            }
        };
        let slot = &mut self.slots[index as usize];
        slot.entry = Some(entry);
        VideoId {
            index,
            generation: slot.generation,
        }
    }

    /// Opens the WebM file `data` at the next frame and plays it as `desc` says (decoded
    /// on the GPU when the player asked for its decode queue,
    /// `PlayerSettings::video_decode`).
    pub fn open(&mut self, data: Arc<[u8]>, desc: VideoDesc) -> VideoId {
        self.alloc_slot(Entry {
            state: State::Pending(data, desc),
            controls: Controls::default(),
            prepared: None,
            texture: None,
            wanted: Vec::new(),
            bindings: Vec::new(),
            events: VecDeque::with_capacity(EVENTS_KEPT),
            closing: false,
        })
    }

    /// Opens an already-prepared [`PreparedVideo`] on the next frame without re-reading or
    /// re-indexing the file, sharing its immutable bytes and frame index across players.
    pub fn open_prepared(&mut self, prepared: Arc<PreparedVideo>, desc: VideoDesc) -> VideoId {
        self.alloc_slot(Entry {
            state: State::Prepared(Arc::clone(&prepared), desc),
            controls: Controls::default(),
            prepared: Some(prepared),
            texture: None,
            wanted: Vec::new(),
            bindings: Vec::new(),
            events: VecDeque::with_capacity(EVENTS_KEPT),
            closing: false,
        })
    }

    /// Returns a cached [`PreparedVideo`] for `asset` at `revision` if already prepared
    /// (zero disk I/O), bumping its LRU timestamp to `frame`.
    pub(crate) fn cached_prepared(
        &mut self,
        asset: AssetId,
        revision: u64,
        frame: u64,
    ) -> Option<Arc<PreparedVideo>> {
        let effective_rev = revision.max(self.cache.current_revision(asset));
        self.cache.get(asset, effective_rev, frame)
    }

    /// Opens a WebM file asynchronously by [`AssetId`] and disk `path` (E14.6a).
    ///
    /// - On cache hit (matching `asset` and at least `revision`), reuses the shared
    ///   [`PreparedVideo`] immediately and creates only per-player GPU resources next frame.
    /// - On cache miss, reads the file and builds its frame index on a background worker
    ///   thread without blocking the render thread; controls issued while loading are queued.
    pub fn open_asset(
        &mut self,
        asset: AssetId,
        path: PathBuf,
        revision: u64,
        desc: VideoDesc,
    ) -> VideoId {
        let effective_rev = revision.max(self.cache.current_revision(asset));
        if !asset.is_none()
            && let Some(prepared) = self.cache.get(asset, effective_rev, self.last_frame)
        {
            return self.open_prepared(prepared, desc);
        }
        let waiting = self
            .slots
            .iter()
            .filter_map(|s| s.entry.as_ref())
            .find_map(|e| {
                if !asset.is_none()
                    && !e.closing
                    && let State::Loading { request, .. } = &e.state
                    && request.asset == asset
                    && request.revision == effective_rev
                {
                    return Some(Arc::clone(request));
                }
                None
            });
        let submit = waiting.is_none();
        let request = waiting.unwrap_or_else(|| {
            Arc::new(Preparation {
                asset,
                revision: effective_rev,
            })
        });
        let job = Arc::downgrade(&request);
        let video_id = self.alloc_slot(Entry {
            state: State::Loading { request, desc },
            controls: Controls::default(),
            prepared: None,
            texture: None,
            wanted: Vec::new(),
            bindings: Vec::new(),
            events: VecDeque::with_capacity(EVENTS_KEPT),
            closing: false,
        });
        if !submit {
            return video_id;
        }
        if self.prep_worker.is_none() {
            match PrepWorker::start() {
                Ok(worker) => self.prep_worker = Some(worker),
                Err(why) => {
                    if let Some(entry) = self.entry_mut(video_id) {
                        entry.state = State::Failed(why);
                    }
                    return video_id;
                }
            }
        }
        if let Some(worker) = &self.prep_worker
            && let Err(why) = worker.submit(PrepJob { request: job, path })
            && let Some(entry) = self.entry_mut(video_id)
        {
            entry.state = State::Failed(why);
        }
        video_id
    }

    /// Closes a video at the next frame: cancels any in-flight background preparation and
    /// restores bound materials.
    pub fn close(&mut self, id: VideoId) {
        if let Some(entry) = self.entry_mut(id) {
            entry.closing = true;
        }
    }

    /// Closes every video at the next frame (the editor's Stop).
    pub(crate) fn close_all(&mut self) {
        for slot in &mut self.slots {
            if let Some(entry) = slot.entry.as_mut() {
                entry.closing = true;
            }
        }
    }

    /// Plays on (from the start once ended).
    pub fn play(&mut self, id: VideoId) {
        self.control(id, |p| p.play(), |c| c.playing = Some(true));
    }

    /// Holds the picture and the sound.
    pub fn pause(&mut self, id: VideoId) {
        self.control(id, |p| p.pause(), |c| c.playing = Some(false));
    }

    /// Goes to `time` seconds.
    pub fn seek(&mut self, id: VideoId, time: f64) {
        self.control(id, |p| p.seek(time), |c| c.seek = Some(time));
    }

    /// Whether it starts over at the end.
    pub fn set_looping(&mut self, id: VideoId, looping: bool) {
        self.control(
            id,
            |p| p.set_looping(looping),
            |c| c.looping = Some(looping),
        );
    }

    /// Plays `speed` times as fast, the sound's pitch with it.
    pub fn set_speed(&mut self, id: VideoId, speed: f64) {
        self.control(id, |p| p.set_speed(speed), |c| c.speed = Some(speed));
    }

    /// Sets linear audio gain without restarting decoding or resetting playback position (E14.6b).
    pub fn set_gain(&mut self, id: VideoId, gain: f32) {
        self.control(id, |p| p.set_gain(gain), |c| c.gain = Some(gain));
    }

    /// Routes video audio to `bus` without restarting decoding or resetting position (E14.6b).
    pub fn set_bus(&mut self, id: VideoId, bus: BusId) {
        self.control(id, |p| p.set_bus(bus), |c| c.bus = Some(bus));
    }

    /// Enables or disables video audio without restarting decoding or resetting position (E14.6b).
    pub fn set_sound_enabled(&mut self, id: VideoId, enabled: bool) {
        self.control(
            id,
            |p| p.set_sound_enabled(enabled),
            |c| c.sound = Some(enabled),
        );
    }

    /// Shows the video in `material`'s `slot` (its texture replaced; the rest of the
    /// material stays). Until the first picture, the material shades with its factors
    /// alone; once the video closes, it is as it was.
    pub fn show_in(&mut self, id: VideoId, material: MaterialId, slot: MaterialSlot) {
        if let Some(entry) = self.entry_mut(id) {
            entry.wanted.push((material, slot));
        }
    }

    /// Load status of `id` (`None` if closed/invalid).
    pub fn status(&self, id: VideoId) -> Option<VideoLoadStatus> {
        let entry = self.entry(id)?;
        Some(match &entry.state {
            State::Pending(..) | State::Loading { .. } | State::Prepared(..) => {
                VideoLoadStatus::Loading
            }
            State::Open(_) => VideoLoadStatus::Open,
            State::Failed(_) => VideoLoadStatus::Failed,
        })
    }

    /// Active decoder backend (`Gpu` or `Software`) once open.
    pub fn decoder_kind(&self, id: VideoId) -> Option<VideoDecoderKind> {
        match &self.entry(id)?.state {
            State::Open(player) => Some(player.decoder_kind()),
            _ => None,
        }
    }

    /// Fallback reason if software decoding is active, `None` while GPU decoding or before open.
    pub fn fallback_reason(&self, id: VideoId) -> Option<&str> {
        match &self.entry(id)?.state {
            State::Open(player) => player.fallback_reason(),
            _ => None,
        }
    }

    /// Shared [`PreparedVideo`] metadata once prepared or open.
    pub fn prepared(&self, id: VideoId) -> Option<&Arc<PreparedVideo>> {
        self.entry(id)?.prepared.as_ref()
    }

    /// The texture pool's texture showing the video, once it is open: for materials of the
    /// game's own (`TextureRef::new`), read as missing until the first picture.
    pub fn texture(&self, id: VideoId) -> Option<TextureId> {
        self.entry(id)?.texture
    }

    /// The video texture's index in the bindless table (`g_textures`, sRGB), once a
    /// picture is in it: for UI sprites.
    pub fn texture_index(&self, id: VideoId) -> Option<u32> {
        match &self.entry(id)?.state {
            State::Open(player) if player.texture().is_written() => {
                Some(player.texture().sampled_index())
            }
            _ => None,
        }
    }

    /// The video's size in pixels, once prepared or open.
    pub fn size(&self, id: VideoId) -> Option<[u32; 2]> {
        let entry = self.entry(id)?;
        match &entry.state {
            State::Open(player) => Some(player.texture().size()),
            _ => entry.prepared.as_ref().map(|p| p.size()),
        }
    }

    /// Its clock in seconds, once open.
    pub fn time(&self, id: VideoId) -> Option<f64> {
        match &self.entry(id)?.state {
            State::Open(player) => Some(player.time()),
            _ => None,
        }
    }

    /// Its length in seconds, once prepared or open.
    pub fn duration(&self, id: VideoId) -> Option<f64> {
        let entry = self.entry(id)?;
        match &entry.state {
            State::Open(player) => Some(player.duration()),
            _ => entry.prepared.as_ref().map(|p| p.duration()),
        }
    }

    /// It plays (open, neither paused nor ended).
    pub fn is_playing(&self, id: VideoId) -> bool {
        matches!(&self.entry(id).map(|e| &e.state), Some(State::Open(p)) if p.is_playing())
    }

    /// It reached its end and stopped.
    pub fn has_ended(&self, id: VideoId) -> bool {
        matches!(&self.entry(id).map(|e| &e.state), Some(State::Open(p)) if p.has_ended())
    }

    /// Why it could not open or play on, if so.
    pub fn error(&self, id: VideoId) -> Option<&str> {
        match &self.entry(id)?.state {
            State::Failed(why) => Some(why),
            _ => None,
        }
    }

    /// What happened to it since the last call (the last few, when not read).
    pub fn events(&mut self, id: VideoId) -> impl Iterator<Item = VideoEvent> + '_ {
        self.entry_mut(id)
            .into_iter()
            .flat_map(|entry| entry.events.drain(..))
    }

    /// Why the player has no sound (the videos then play without it).
    pub fn sound_error(&self) -> Option<&str> {
        self.sound_error.as_deref()
    }

    fn entry(&self, id: VideoId) -> Option<&Entry> {
        let slot = self.slots.get(id.index as usize)?;
        (slot.generation == id.generation)
            .then_some(slot.entry.as_ref())
            .flatten()
    }

    fn entry_mut(&mut self, id: VideoId) -> Option<&mut Entry> {
        let slot = self.slots.get_mut(id.index as usize)?;
        (slot.generation == id.generation)
            .then_some(slot.entry.as_mut())
            .flatten()
    }

    /// Applies a control to an open video, or keeps it for when it opens.
    fn control(
        &mut self,
        id: VideoId,
        open: impl FnOnce(&mut VideoPlayer),
        pending: impl FnOnce(&mut Controls),
    ) {
        if let Some(entry) = self.entry_mut(id) {
            match &mut entry.state {
                State::Open(player) => open(player),
                State::Pending(..) | State::Loading { .. } | State::Prepared(..) => {
                    pending(&mut entry.controls);
                }
                State::Failed(_) => {}
            }
        }
    }

    /// Drains finished background preparation jobs without blocking.
    fn poll_prepared(&mut self, frame: u64) {
        let Some(worker) = &self.prep_worker else {
            return;
        };
        while let Ok(done) = worker.rx.try_recv() {
            let Some(completed) = done.request.upgrade() else {
                continue;
            };
            let mut cached = false;
            for entry in self.slots.iter_mut().filter_map(|s| s.entry.as_mut()) {
                let State::Loading { request, desc } = &entry.state else {
                    continue;
                };
                if entry.closing || !Arc::ptr_eq(request, &completed) {
                    continue;
                }
                match &done.result {
                    Ok(prepared) => {
                        if !cached {
                            self.cache.insert(
                                completed.asset,
                                completed.revision,
                                Arc::clone(prepared),
                                frame,
                            );
                            cached = true;
                        }
                        entry.prepared = Some(Arc::clone(prepared));
                        entry.state = State::Prepared(Arc::clone(prepared), *desc);
                    }
                    Err(why) => entry.state = State::Failed(why.clone()),
                }
            }
        }
    }

    /// Computes how many `rav1d` threads a newly opening player should receive under the
    /// shared MT-10 CPU decode budget when `desc.threads == 0`.
    fn choose_sw_threads(&self, requested: u32, remaining_opens: usize) -> u32 {
        if requested > 0 {
            return requested;
        }
        let used = self.total_software_threads();
        let remaining_budget = self.sw_thread_budget.saturating_sub(used);
        (remaining_budget / (remaining_opens.max(1) as u32)).max(1)
    }

    /// The frame's work before the frame graph is built (the player's): polls background
    /// preparations, opens, closes, binds materials, and advances every video by `dt`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn update(
        &mut self,
        device: &Device,
        allocator: &mut Allocator,
        bindless: &Bindless,
        textures: &mut TexturePool,
        materials: &mut MaterialTable,
        frame: u64,
        in_flight: usize,
        dt: f64,
        sound: &mut crate::sound::Sound,
    ) {
        self.last_frame = frame;
        if self.slots.is_empty() && self.retired.is_empty() {
            return;
        }
        engine_profiler::zone!("app::Videos::update");
        self.poll_prepared(frame);
        if self.sound_error.as_deref() != sound.error() {
            self.sound_error = sound.error().map(str::to_owned);
        }
        let completed = frame.saturating_sub(in_flight as u64);
        let mut i = 0;
        while i < self.retired.len() {
            if self.retired[i].1 <= completed {
                let (player, _) = self.retired.swap_remove(i);
                // SAFETY: the frames that read it have finished; it is this device's.
                unsafe { (*player).destroy(device, allocator, bindless, sound.live(), completed) };
            } else {
                i += 1;
            }
        }
        let mut remaining_opens = self
            .slots
            .iter()
            .filter_map(|s| s.entry.as_ref())
            .filter(|e| !e.closing && matches!(e.state, State::Pending(..) | State::Prepared(..)))
            .count();
        // On Radeon, replacing an AV1 session before the previous one retires
        // can produce static green frames despite increasing decode timestamps.
        // Leave incoming opens queued until retirement. No GPU wait, no delay
        // for independent players opening together or for ongoing playback.
        let retiring_decode = remaining_opens != 0
            && device.adapter().vendor_id == 0x1002
            && (self.retired.iter().any(|(p, _)| p.decodes_on_gpu())
                || self.slots.iter().filter_map(|s| s.entry.as_ref()).any(|e| {
                    e.closing && matches!(&e.state, State::Open(p) if p.decodes_on_gpu())
                }));
        let latency = sound.latency();
        for index in 0..self.slots.len() {
            let Some(entry) = self.slots[index].entry.as_ref() else {
                continue;
            };
            if entry.closing {
                let entry = self.slots[index].entry.take();
                self.slots[index].generation = self.slots[index].generation.wrapping_add(1);
                self.free.push(index as u32);
                if let Some(mut entry) = entry {
                    unbind(&mut entry, textures, materials, bindless, frame);
                    if let State::Open(player) = entry.state {
                        self.retired.push((player, frame));
                    }
                }
                continue;
            }
            if retiring_decode && matches!(entry.state, State::Pending(..) | State::Prepared(..)) {
                continue;
            }
            let opening = match &entry.state {
                State::Pending(data, desc) => Some((None, Some(Arc::clone(data)), *desc)),
                State::Prepared(prepared, desc) => Some((Some(Arc::clone(prepared)), None, *desc)),
                _ => None,
            };
            if let Some((prepared_opt, raw_opt, desc)) = opening {
                let threads = self.choose_sw_threads(desc.threads, remaining_opens);
                remaining_opens = remaining_opens.saturating_sub(1);
                if desc.sound {
                    sound.want_output();
                }
                if self.converter.is_none() {
                    match Converter::new(device, bindless) {
                        Ok(converter) => self.converter = Some(converter),
                        Err(e) => {
                            if let Some(entry) = self.slots[index].entry.as_mut() {
                                entry.state = State::Failed(e.to_string());
                            }
                            continue;
                        }
                    }
                }
                let prepared = match (prepared_opt, raw_opt) {
                    (Some(p), _) => Ok(p),
                    (None, Some(data)) => PreparedVideo::prepare(data).map(Arc::new),
                    (None, None) => unreachable!(),
                };
                let Some(entry) = self.slots[index].entry.as_mut() else {
                    continue;
                };
                let prepared = match prepared {
                    Ok(p) => p,
                    Err(e) => {
                        entry.state = State::Failed(e.to_string());
                        continue;
                    }
                };
                let desc = VideoDesc {
                    sound: desc.sound && sound.available(),
                    threads,
                    ..desc
                };
                match VideoPlayer::open_prepared(
                    device, allocator, bindless, &prepared, &desc, in_flight,
                ) {
                    Ok(mut player) => {
                        let c = core::mem::take(&mut entry.controls);
                        if let Some(looping) = c.looping {
                            player.set_looping(looping);
                        }
                        if let Some(speed) = c.speed {
                            player.set_speed(speed);
                        }
                        if let Some(gain) = c.gain {
                            player.set_gain(gain);
                        }
                        if let Some(bus) = c.bus {
                            player.set_bus(bus);
                        }
                        if let Some(enabled) = c.sound {
                            player.set_sound_enabled(enabled && sound.available());
                        }
                        if let Some(time) = c.seek {
                            player.seek(time);
                        }
                        match c.playing {
                            Some(true) => player.play(),
                            Some(false) => player.pause(),
                            None => {}
                        }
                        entry.prepared = Some(prepared);
                        entry.texture = Some(textures.add_external());
                        entry.state = State::Open(Box::new(player));
                    }
                    Err(e) => entry.state = State::Failed(e.to_string()),
                }
            }
            let Some(entry) = self.slots[index].entry.as_mut() else {
                continue;
            };
            if let (Some(texture), false) = (entry.texture, entry.wanted.is_empty()) {
                for (material, slot) in entry.wanted.drain(..) {
                    let original = materials.get(material).copied();
                    if let Some(mut desc) = original {
                        let shown = Some(TextureRef::new(texture));
                        match slot {
                            MaterialSlot::BaseColor => desc.base_color_texture = shown,
                            MaterialSlot::Emissive => desc.emissive_texture = shown,
                        }
                        materials.set(material, desc);
                    }
                    entry.bindings.push(Binding { material, original });
                }
            }
            let State::Open(player) = &mut entry.state else {
                continue;
            };
            if player.sound_enabled() && player.is_playing() && sound.available() {
                sound.want_output();
            }
            let tick = Tick {
                frame,
                in_flight: in_flight as u64,
                dt,
                audio: sound.live(),
                latency,
            };
            match player.update(device, allocator, bindless, tick) {
                Ok(()) => {
                    for event in player.events() {
                        if entry.events.len() == EVENTS_KEPT {
                            entry.events.pop_front();
                        }
                        entry.events.push_back(event);
                    }
                }
                Err(e) => {
                    let why = e.to_string();
                    fail(
                        entry,
                        why,
                        textures,
                        materials,
                        bindless,
                        frame,
                        &mut self.retired,
                    );
                }
            }
        }
    }

    /// The frame graph's conversions of the videos' new pictures, declared before every
    /// pass that may sample them (the player's, at the start of the frame graph).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn add_passes<'g>(
        &'g mut self,
        fg: &mut FrameGraph<'g>,
        device: &Device,
        bindless: &'g Bindless,
        textures: &mut TexturePool,
        materials: &mut MaterialTable,
        frame: u64,
        slot: usize,
    ) {
        let Self {
            slots,
            converter,
            retired,
            ..
        } = self;
        let Some(converter) = converter.as_ref() else {
            return;
        };
        for entry in slots.iter_mut().filter_map(|s| s.entry.as_mut()) {
            let State::Open(player) = &mut entry.state else {
                continue;
            };
            let written = player.texture().is_written();
            if let Err(e) = player.add_pass(fg, converter, bindless, device, frame, slot) {
                fail(
                    entry,
                    e.to_string(),
                    textures,
                    materials,
                    bindless,
                    frame,
                    retired,
                );
                continue;
            }
            if !written
                && player.texture().is_written()
                && let Some(texture) = entry.texture
            {
                // Sampled from this frame on: its first picture is converted before the
                // frame's other passes.
                textures.set_external(texture, Some(player.texture().sampled_index()));
            }
        }
    }

    /// Destroys every video, joins the background preparation worker, and stops the sound.
    ///
    /// # Safety
    ///
    /// The device is idle; `device`, `allocator` and `bindless` made the videos.
    pub(crate) unsafe fn destroy(
        &mut self,
        device: &Device,
        allocator: &mut Allocator,
        bindless: &Bindless,
        frame: u64,
        mut audio: Option<&mut Audio>,
    ) {
        for slot in &mut self.slots {
            if let Some(entry) = slot.entry.take()
                && let State::Open(player) = entry.state
            {
                self.retired.push((player, frame));
            }
        }
        self.prep_worker = None;
        for (player, _) in self.retired.drain(..) {
            // SAFETY: the device is idle (the caller's contract).
            unsafe { (*player).destroy(device, allocator, bindless, audio.as_deref_mut(), frame) };
        }
        self.converter = None;
        self.cache.entries.clear();
        self.cache.total_bytes = 0;
    }
}

/// A video that failed: its error kept, its player destroyed once this frame finishes.
fn fail(
    entry: &mut Entry,
    why: String,
    textures: &mut TexturePool,
    materials: &mut MaterialTable,
    bindless: &Bindless,
    frame: u64,
    retired: &mut Vec<(Box<VideoPlayer>, u64)>,
) {
    unbind(entry, textures, materials, bindless, frame);
    if let State::Open(player) = core::mem::replace(&mut entry.state, State::Failed(why)) {
        retired.push((player, frame));
    }
}

/// Gives the video's materials back what they had, and forgets its texture.
fn unbind(
    entry: &mut Entry,
    textures: &mut TexturePool,
    materials: &mut MaterialTable,
    bindless: &Bindless,
    frame: u64,
) {
    for binding in entry.bindings.drain(..) {
        if let Some(original) = binding.original {
            materials.set(binding.material, original);
        }
    }
    if let Some(texture) = entry.texture.take() {
        // An external texture: the video's player keeps its image and index.
        textures.remove(texture, frame, bindless);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIP: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../engine_video/tests/clips/svt_8bit_320x180.webm"
    );

    #[test]
    fn prepared_video_cache_shares_data_enforces_budget_and_invalidates_generation() {
        let bytes: Arc<[u8]> = std::fs::read(CLIP).unwrap().into();
        let prep_a = Arc::new(PreparedVideo::prepare(Arc::clone(&bytes)).unwrap());
        let prep_b = Arc::new(PreparedVideo::prepare(Arc::clone(&bytes)).unwrap());
        assert_eq!(prep_a.size(), [320, 180]);
        assert!(prep_a.duration() > 0.0);
        assert_eq!(prep_a.bit_depth(), 8);
        assert!(prep_a.byte_len() >= bytes.len());

        let id_a = AssetId::new();
        let id_b = AssetId::new();
        // Budget fits one clip, not two.
        let one_clip = prep_a.byte_len();
        let mut cache = VideoCache::new(one_clip + 64);

        cache.insert(id_a, 0, Arc::clone(&prep_a), 1);
        assert_eq!(cache.entries.len(), 1);
        // Active reference (strong_count > 1) prevents eviction while in use.
        let live_ref = cache.get(id_a, 0, 2).unwrap();
        assert!(Arc::ptr_eq(&live_ref, &prep_a));
        // Drop external clones except cache + live_ref -> strong_count == 2 -> cannot evict A.
        drop(prep_a);
        cache.insert(id_b, 0, Arc::clone(&prep_b), 3);
        assert!(
            cache.get(id_a, 0, 4).is_some(),
            "in-use clip must not be evicted"
        );
        // Release live_ref -> A now has strong_count == 1 -> inserting B evicts A cleanly.
        drop(live_ref);
        cache.insert(id_b, 0, Arc::clone(&prep_b), 5);
        assert!(
            cache.get(id_a, 0, 6).is_none(),
            "LRU unreferenced clip evicted"
        );
        assert!(cache.get(id_b, 0, 6).is_some());
        assert!(cache.total_bytes <= one_clip + 64);

        // Hot-reload invalidation bumps revision and rejects stale preparations.
        let rev = cache.invalidate(id_b);
        assert_eq!(rev, 1);
        assert!(cache.get(id_b, 0, 7).is_none());
        cache.insert(id_b, 0, Arc::clone(&prep_b), 8);
        assert!(
            cache.get(id_b, 0, 9).is_none(),
            "stale generation must not re-enter cache"
        );
        cache.insert(id_b, rev, Arc::clone(&prep_b), 10);
        assert!(cache.get(id_b, rev, 11).is_some());
    }

    #[test]
    fn software_thread_budget_divides_cleanly_without_oversubscription() {
        let mut videos = Videos::new();
        videos.set_software_thread_budget(4);
        assert_eq!(videos.choose_sw_threads(0, 1), 4);
        assert_eq!(videos.choose_sw_threads(0, 2), 2);
        assert_eq!(videos.choose_sw_threads(0, 4), 1);
        assert_eq!(videos.choose_sw_threads(0, 8), 1);
        assert_eq!(
            videos.choose_sw_threads(3, 4),
            3,
            "explicit threads respected"
        );
    }
}
