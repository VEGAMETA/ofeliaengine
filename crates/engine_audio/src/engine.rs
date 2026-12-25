//! The game-thread side: [`Audio`].

use crate::clip::Clip;
use crate::command::{BusChange, Command, NO_BUS, Return, Source, VoiceChange, VoiceStart};
use crate::dsp::Effect;
use crate::graph::{BusNode, EffectNode, Graph, SendNode};
use crate::mixer::{Renderer, RendererParts};
use crate::shared::Shared;
use crate::spatial::{Emitter, Listener};
use crate::stream::{DecodeError, Decoder, PreparedStream, StreamJob, StreamRing, Streamer};
use core::fmt;
use engine_core::math::Vec3;
use engine_core::spsc::{self, Consumer, Producer};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Capacities, fixed at creation so the audio thread never grows anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioConfig {
    /// Logical voices (playing sounds, mixed or virtual). Default 1024.
    pub max_voices: u32,
    /// Voices mixed at once; the rest are virtual (their position advances, nothing is
    /// mixed). Default 128.
    pub max_real_voices: u32,
    /// Buses including the master. Default 64.
    pub max_buses: u32,
    /// Sends. Default 128.
    pub max_sends: u32,
    /// Effects on all buses together. Default 128.
    pub max_effects: u32,
    /// Commands queued between two render calls before they spill into a game-side
    /// overflow queue. Default 2048.
    pub command_capacity: u32,
    /// Decoded audio kept ahead of each stream, in milliseconds (rounded up to a power of
    /// two of frames). Default 500: room for a slow disk read without a gap.
    pub stream_buffer_ms: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            max_voices: 1024,
            max_real_voices: 128,
            max_buses: 64,
            max_sends: 128,
            max_effects: 128,
            command_capacity: 2048,
            stream_buffer_ms: 500,
        }
    }
}

/// A playing sound. Stays valid until the sound ends; afterwards every call with it is
/// ignored and [`Audio::is_playing`] returns `false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VoiceHandle {
    index: u32,
    generation: u32,
}

/// A bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BusId(u16);

impl BusId {
    /// The master bus: every other bus ends up here, and it feeds the output.
    pub const MASTER: Self = Self(0);

    /// Index of the bus (for meters and tables).
    pub fn index(self) -> usize {
        usize::from(self.0)
    }
}

/// A send from one bus to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SendId {
    index: u32,
    generation: u32,
}

/// An effect on a bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct EffectId {
    index: u32,
    generation: u32,
}

/// Where a send taps its bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SendTap {
    /// After the bus's effects, before its fader: the send ignores the bus's volume.
    PreFader,
    /// After the fader (the usual choice for reverb sends).
    #[default]
    PostFader,
}

/// How to play a clip.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlayParams {
    /// Bus to play on.
    pub bus: BusId,
    /// Linear gain.
    pub gain: f32,
    /// -1 (left) .. 1 (right). Mono clips pan with constant power (-3 dB each side at the
    /// centre); stereo clips balance.
    pub pan: f32,
    /// Playback rate ratio: 2 is an octave up and twice as fast.
    pub pitch: f32,
    /// Loop until stopped.
    pub looping: bool,
    /// Higher wins when voices compete for the real-voice limits. Default 128.
    pub priority: u8,
    /// Mixer frame to start at ([`Audio::clock`]), for sample-accurate timing. A time
    /// already past when the command arrives starts at once, skipping ahead so the sound
    /// stays in time. `None` starts with the next rendered block.
    pub start_at: Option<u64>,
    /// Fade-in in seconds.
    pub fade_in: f32,
    /// Frame of the sound to start from, at its own rate (seconds × its sample rate): a
    /// clip starts there (inside it when looping; a one-shot past its end ends at once),
    /// and [`Audio::play_stream`] seeks its decoder there first. Saves resume sounds with
    /// it ([`Audio::position`]).
    pub offset: u64,
    /// Place the sound in the world: gain, pan, pitch and a low-pass then follow the
    /// emitter as heard by the [`Listener`] ([`crate::spatial`]). `gain`, `pan` and `pitch`
    /// still apply on top. `None` plays it as is (music, UI).
    pub spatial: Option<Emitter>,
}

impl Default for PlayParams {
    fn default() -> Self {
        Self {
            bus: BusId::MASTER,
            gain: 1.0,
            pan: 0.0,
            pitch: 1.0,
            looping: false,
            priority: 128,
            start_at: None,
            fade_in: 0.0,
            offset: 0,
            spatial: None,
        }
    }
}

/// The mixer clock as last published by the audio thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioClock {
    /// Frames rendered so far.
    pub frames: u64,
    /// Output sample rate in Hz.
    pub sample_rate: u32,
}

impl AudioClock {
    /// The clock in seconds.
    pub fn seconds(&self) -> f64 {
        self.frames as f64 / f64::from(self.sample_rate.max(1))
    }

    /// The frame `seconds` after this clock reading.
    pub fn frames_after(&self, seconds: f64) -> u64 {
        self.frames + (seconds.max(0.0) * f64::from(self.sample_rate)).round() as u64
    }
}

/// Errors from [`Audio`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    /// All voices are in use ([`AudioConfig::max_voices`]).
    VoicesExhausted,
    /// All bus, send or effect slots are in use.
    TooMany(&'static str),
    /// The bus, send or effect does not exist (or was removed).
    Unknown(&'static str),
    /// The master bus cannot be removed or given a parent.
    Master,
    /// The change would make the graph cyclic (a bus feeding itself through parents,
    /// sends or sidechains). The graph is left as it was.
    Cycle,
    /// A stream could not start: its decoder failed or has an unsupported format.
    Decode(DecodeError),
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VoicesExhausted => f.write_str("all voices are in use"),
            Self::TooMany(what) => write!(f, "no free {what} slot"),
            Self::Unknown(what) => write!(f, "unknown {what}"),
            Self::Master => f.write_str("the master bus cannot be removed or re-parented"),
            Self::Cycle => f.write_str("the change would make the bus graph cyclic"),
            Self::Decode(e) => write!(f, "stream: {e}"),
        }
    }
}

impl std::error::Error for AudioError {}

#[derive(Clone, Default)]
struct VoiceSlot {
    generation: u32,
    playing: bool,
    /// A stream voice's ring: its position ([`Audio::stream_position`]).
    stream: Option<Arc<StreamRing>>,
    /// A stream's start, length and looping, for [`Audio::position`].
    offset: u64,
    length: Option<u64>,
    looping: bool,
}

/// DSP processing time of one bus over a profiling interval ([`Audio::take_dsp_profile`]).
///
/// `own_ns` (sends, fader, meters, parent mix) and `effects_ns` (sum of the bus's live
/// effects) are disjoint, and `total_ns == own_ns + effects_ns` with no double counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BusDspLoad {
    /// Bus identifier.
    pub bus: BusId,
    /// Bus processing time excluding its effects, in nanoseconds.
    pub own_ns: u64,
    /// Sum of its live effects' processing time, in nanoseconds.
    pub effects_ns: u64,
    /// Total bus time (`own_ns + effects_ns`), in nanoseconds.
    pub total_ns: u64,
}

/// DSP processing time of one effect or plugin slot over a profiling interval
/// ([`Audio::take_dsp_profile`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffectDspLoad {
    /// Generational effect handle (covers built-in effects and future VST3 plugins).
    pub id: EffectId,
    /// Bus the effect runs on.
    pub bus: BusId,
    /// Effect `process()` time over the interval, in nanoseconds.
    pub dsp_ns: u64,
}

/// Consistent snapshot of audio-thread DSP work over one profiling interval
/// ([`Audio::take_dsp_profile`]). Reuse one instance across intervals to avoid allocating.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDspProfile {
    /// Audio sample frames rendered during the interval.
    pub frames: u64,
    /// Mixer sub-blocks processed during the interval (separate from `frames`).
    pub blocks: u64,
    /// Output sample rate in Hz active during the interval.
    pub sample_rate: u32,
    /// Per-bus DSP timings for every live bus.
    pub buses: Vec<BusDspLoad>,
    /// Per-effect / per-plugin DSP timings for every live effect matching its generation.
    pub effects: Vec<EffectDspLoad>,
}

impl AudioDspProfile {
    /// Real-time audio duration represented by [`Self::frames`] at [`Self::sample_rate`],
    /// in nanoseconds.
    pub fn budget_ns(&self) -> f64 {
        if self.frames == 0 || self.sample_rate == 0 {
            return 0.0;
        }
        self.frames as f64 / f64::from(self.sample_rate) * 1e9
    }

    /// Share of the real-time audio budget consumed by `dsp_ns`, in percent (`0..=100+`).
    pub fn load_pct(&self, dsp_ns: u64) -> f32 {
        let budget = self.budget_ns();
        if budget <= 0.0 {
            0.0
        } else {
            (dsp_ns as f64 / budget * 100.0) as f32
        }
    }

    /// Average microseconds per processed sub-block for `dsp_ns`.
    pub fn us_per_block(&self, dsp_ns: u64) -> f32 {
        if self.blocks == 0 {
            0.0
        } else {
            (dsp_ns as f64 / self.blocks as f64 / 1e3) as f32
        }
    }

    /// Clears the counters while keeping the vectors' capacities for reuse.
    pub fn clear(&mut self) {
        self.frames = 0;
        self.blocks = 0;
        self.sample_rate = 0;
        self.buses.clear();
        self.effects.clear();
    }
}

/// The game-thread half of the mixer: plays sounds and edits buses, sends and effects.
/// Every call returns immediately; the audio thread applies the changes at its next block.
/// Call [`Audio::update`] once per frame to reclaim finished voices.
pub struct Audio {
    commands: Producer<Command>,
    /// Commands that did not fit in the ring, in order; sent before anything newer.
    overflow: VecDeque<Command>,
    returns: Consumer<Return>,
    voices: Vec<VoiceSlot>,
    free_voices: Vec<u32>,
    graph: Graph,
    send_generations: Vec<u32>,
    effect_generations: Vec<u32>,
    bus_limit: usize,
    send_limit: usize,
    effect_limit: usize,
    shared: Arc<Shared>,
    /// Bank swapped off the audio thread that was still mid-`render()` at swap time:
    /// `(bank_index, odd_audio_epoch)`. Drained non-blockingly on the next call.
    draining_bank: Option<(usize, u64)>,
    stream_frames_ms: u32,
    /// The stream thread, started with the first stream.
    streamer: Option<Streamer>,
    stream_errors: Arc<AtomicU64>,
}

impl Audio {
    /// Creates the mixer: the game side and the [`Renderer`] for the audio thread.
    pub fn new(config: &AudioConfig) -> (Self, Renderer) {
        let max_voices = config.max_voices.clamp(1, 1 << 24) as usize;
        let max_buses = config.max_buses.clamp(1, u32::from(NO_BUS)) as usize;
        let max_sends = config.max_sends as usize;
        let max_effects = config.max_effects as usize;
        let (commands, command_rx) = spsc::channel(config.command_capacity.max(16) as usize);
        // Every returned object is a finished voice, a replaced schedule or a removed
        // effect; room for all of them at once plus schedules means the renderer never
        // has to hold on to one.
        let (returns_tx, returns) = spsc::channel(max_voices + max_effects + 256);
        let shared = Arc::new(Shared::new(max_buses, max_voices, max_effects));
        let graph = Graph::new();
        let schedule = Box::new(graph.compile().unwrap_or_default());
        let renderer = Renderer::new(RendererParts {
            commands: command_rx,
            returns: returns_tx,
            shared: shared.clone(),
            max_voices,
            max_real: config.max_real_voices.max(1),
            max_buses,
            max_sends,
            max_effects,
            schedule,
        });
        let audio = Self {
            commands,
            overflow: VecDeque::with_capacity(256),
            returns,
            voices: vec![VoiceSlot::default(); max_voices],
            free_voices: (0..max_voices as u32).rev().collect(),
            graph,
            send_generations: Vec::new(),
            effect_generations: Vec::new(),
            bus_limit: max_buses,
            send_limit: max_sends,
            effect_limit: max_effects,
            shared,
            draining_bank: None,
            stream_frames_ms: config.stream_buffer_ms.max(20),
            streamer: None,
            stream_errors: Arc::new(AtomicU64::new(0)),
        };
        (audio, renderer)
    }

    fn send(&mut self, command: Command) {
        if self.overflow.is_empty() {
            if let Err(command) = self.commands.push(command) {
                self.overflow.push_back(command);
            }
        } else {
            self.overflow.push_back(command);
        }
    }

    /// Reclaims finished voices and frees what the audio thread handed back; sends
    /// commands that overflowed the ring. Call once per frame.
    pub fn update(&mut self) {
        while let Some(r) = self.returns.pop() {
            if let Return::VoiceEnded { slot, .. } = r
                && let Some(v) = self.voices.get_mut(slot as usize)
            {
                v.playing = false;
                v.stream = None;
                v.generation = v.generation.wrapping_add(1);
                self.free_voices.push(slot);
            }
            // Clips, schedules and effects are dropped here, on the game thread.
        }
        while let Some(command) = self.overflow.pop_front() {
            if let Err(command) = self.commands.push(command) {
                self.overflow.push_front(command);
                break;
            }
        }
    }

    /// Plays `clip` on the master bus.
    pub fn play(&mut self, clip: &Clip) -> Result<VoiceHandle, AudioError> {
        self.play_with(clip, &PlayParams::default())
    }

    /// Plays `clip` with `params`.
    pub fn play_with(
        &mut self,
        clip: &Clip,
        params: &PlayParams,
    ) -> Result<VoiceHandle, AudioError> {
        self.start(Source::Clip(clip.clone()), params)
    }

    /// Plays a long sound (music, ambience, dialogue) while it decodes: the stream thread
    /// keeps [`AudioConfig::stream_buffer_ms`] of it decoded ahead, and only that much is
    /// in memory. `params.looping` starts it over at the end; `params.offset` seeks there
    /// first. The first part is decoded here, before this returns (a few milliseconds, and
    /// about 1 ms more per second of offset), so it starts at once: [`PreparedStream`]
    /// does that work on another thread.
    ///
    /// Short sounds played often are cheaper as clips: `Clip::from_decoder`.
    pub fn play_stream(
        &mut self,
        decoder: Box<dyn Decoder>,
        params: &PlayParams,
    ) -> Result<VoiceHandle, AudioError> {
        engine_profiler::zone!("audio::play_stream");
        if self.graph.bus(params.bus.0).is_none() {
            return Err(AudioError::Unknown("bus"));
        }
        if self.free_voices.is_empty() {
            return Err(AudioError::VoicesExhausted);
        }
        let stream = PreparedStream::new(
            decoder,
            params.offset,
            params.looping,
            self.stream_frames_ms,
        )
        .map_err(AudioError::Decode)?;
        self.play_prepared(stream, params)
    }

    /// Plays a stream prepared on any thread ([`PreparedStream::new`]): nothing is decoded
    /// here. Its own offset and looping replace `params.offset` and `params.looping`.
    pub fn play_prepared(
        &mut self,
        stream: PreparedStream,
        params: &PlayParams,
    ) -> Result<VoiceHandle, AudioError> {
        let PreparedStream {
            ring,
            decoder,
            looping,
            offset,
            length,
        } = stream;
        let params = PlayParams {
            looping,
            offset: 0,
            ..*params
        };
        let handle = self.start(Source::Stream(ring.clone()), &params)?;
        let slot = &mut self.voices[handle.index as usize];
        slot.stream = Some(ring.clone());
        slot.offset = offset;
        slot.length = length;
        slot.looping = looping;
        if let Some(decoder) = decoder {
            let job = StreamJob {
                ring,
                decoder,
                looping,
                errors: self.stream_errors.clone(),
            };
            self.streamer.get_or_insert_with(Streamer::start).add(job);
        }
        Ok(handle)
    }

    /// The ring length streams are given, in milliseconds ([`PreparedStream::new`]).
    pub fn stream_buffer_ms(&self) -> u32 {
        self.stream_frames_ms
    }

    fn start(&mut self, source: Source, params: &PlayParams) -> Result<VoiceHandle, AudioError> {
        let bus = if self.graph.bus(params.bus.0).is_some() {
            params.bus.0
        } else {
            return Err(AudioError::Unknown("bus"));
        };
        let index = self.free_voices.pop().ok_or(AudioError::VoicesExhausted)?;
        if let Source::Clip(clip) = &source {
            // Where it starts, until the audio thread says where it is. The slot was free,
            // so its last voice has ended and nothing overwrites this before the new one
            // plays.
            let frames = clip.frames() as u64;
            let start = match params.offset {
                o if o < frames => o,
                o if params.looping && frames > 0 => o % frames,
                _ => frames,
            };
            if let Some(at) = self.shared.positions.get(index as usize) {
                at.store(start, Ordering::Relaxed);
            }
        }
        let slot = &mut self.voices[index as usize];
        slot.playing = true;
        slot.stream = None;
        slot.offset = 0;
        slot.length = None;
        slot.looping = params.looping;
        let handle = VoiceHandle {
            index,
            generation: slot.generation,
        };
        self.send(Command::Play {
            slot: index,
            source,
            start: VoiceStart {
                bus,
                gain: params.gain,
                pan: params.pan,
                pitch: params.pitch,
                looping: params.looping,
                priority: params.priority,
                start_at: params.start_at,
                fade_in: params.fade_in,
                offset: params.offset,
                spatial: params.spatial,
            },
        });
        Ok(handle)
    }

    /// How many frames of stream `voice` the mixer has taken, at the stream's own rate
    /// (a looping stream keeps counting): where it is in the mix. The listener hears a
    /// frame the output's latency later (`Output::info`'s `queue_frames` and
    /// `stream_latency_frames`). `None` for a voice that is not a playing stream.
    pub fn stream_position(&self, voice: VoiceHandle) -> Option<u64> {
        let slot = self.voices.get(voice.index as usize)?;
        if !(slot.playing && slot.generation == voice.generation) {
            return None;
        }
        slot.stream.as_ref().map(|ring| ring.released())
    }

    /// Where the mixer is in the voice's sound: its frame, at the sound's own rate, as of
    /// the last render call. Exact through pitch, Doppler and virtual stretches; inside the
    /// sound for a looping one. The listener hears it the output's latency later.
    /// `None` once the voice has ended.
    ///
    /// Saves keep it and start the sound again there ([`PlayParams::offset`]).
    pub fn position(&self, voice: VoiceHandle) -> Option<u64> {
        let slot = self.voices.get(voice.index as usize)?;
        if !(slot.playing && slot.generation == voice.generation) {
            return None;
        }
        Some(match &slot.stream {
            Some(ring) => {
                let at = slot.offset + ring.released();
                match slot.length {
                    Some(n) if slot.looping && n > 0 => at % n,
                    Some(n) => at.min(n),
                    None => at,
                }
            }
            None => self
                .shared
                .positions
                .get(voice.index as usize)
                .map_or(0, |at| at.load(Ordering::Relaxed)),
        })
    }

    /// Whether the voice is still playing (until the audio thread reports its end and
    /// [`Audio::update`] has run).
    pub fn is_playing(&self, voice: VoiceHandle) -> bool {
        self.voices
            .get(voice.index as usize)
            .is_some_and(|v| v.playing && v.generation == voice.generation)
    }

    fn voice_command(&mut self, voice: VoiceHandle, change: VoiceChange) {
        if self.is_playing(voice) {
            self.send(Command::Voice {
                slot: voice.index,
                change,
            });
        }
    }

    /// Fades the voice out over `fade` seconds (at least about 1 ms, so it never clicks),
    /// then ends it.
    pub fn stop(&mut self, voice: VoiceHandle, fade: f32) {
        self.voice_command(voice, VoiceChange::Stop(fade));
    }

    /// Changes the voice's gain over `ramp` seconds.
    pub fn set_voice_gain(&mut self, voice: VoiceHandle, gain: f32, ramp: f32) {
        self.voice_command(voice, VoiceChange::Gain(gain, ramp));
    }

    /// Changes the voice's pan over `ramp` seconds.
    pub fn set_voice_pan(&mut self, voice: VoiceHandle, pan: f32, ramp: f32) {
        self.voice_command(voice, VoiceChange::Pan(pan, ramp));
    }

    /// Changes the voice's pitch (playback rate ratio).
    pub fn set_voice_pitch(&mut self, voice: VoiceHandle, pitch: f32) {
        self.voice_command(voice, VoiceChange::Pitch(pitch));
    }

    /// Reroutes a playing voice to `bus` without restarting it or changing its playback
    /// position. Returns `false` if `bus` does not exist in the mixer graph.
    pub fn set_voice_bus(&mut self, voice: VoiceHandle, bus: BusId) -> bool {
        if self.graph.bus(bus.0).is_none() {
            return false;
        }
        self.voice_command(voice, VoiceChange::Bus(bus.0));
        true
    }

    /// Moves a spatial voice (one played with [`PlayParams::spatial`]); `velocity` in m/s
    /// drives the Doppler effect. Call each frame for sounds that move.
    pub fn set_voice_position(&mut self, voice: VoiceHandle, position: Vec3, velocity: Vec3) {
        self.voice_command(voice, VoiceChange::Position(position, velocity));
    }

    /// How much is between a spatial voice and the listener, 0 (nothing) .. 1 (a wall):
    /// full occlusion is 15 dB quieter and muffled to about 600 Hz. Usually from a ray
    /// cast, a few times per second.
    pub fn set_voice_occlusion(&mut self, voice: VoiceHandle, occlusion: f32) {
        self.voice_command(voice, VoiceChange::Occlusion(occlusion));
    }

    /// Where spatial voices are heard from. Call once per frame (usually from the camera).
    pub fn set_listener(&mut self, listener: &Listener) {
        self.send(Command::Listener(*listener));
    }

    fn compile_and_send(&mut self) -> bool {
        match self.graph.compile() {
            Some(schedule) => {
                self.send(Command::Schedule(Box::new(schedule)));
                true
            }
            None => false,
        }
    }

    /// Adds a bus feeding `parent`.
    pub fn add_bus(&mut self, name: &str, parent: BusId) -> Result<BusId, AudioError> {
        if self.graph.bus(parent.0).is_none() {
            return Err(AudioError::Unknown("bus"));
        }
        let node = BusNode {
            name: name.to_owned(),
            parent: parent.0,
            effects: Vec::new(),
        };
        let index = match self.graph.buses.iter().position(Option::is_none) {
            Some(i) => {
                self.graph.buses[i] = Some(node);
                i
            }
            None if self.graph.buses.len() < self.bus_limit => {
                self.graph.buses.push(Some(node));
                self.graph.buses.len() - 1
            }
            None => return Err(AudioError::TooMany("bus")),
        };
        let bus = index as u16;
        // A reused slot starts with default fader settings.
        self.send(Command::Bus {
            bus,
            change: BusChange::Gain(1.0, 0.0),
        });
        self.send(Command::Bus {
            bus,
            change: BusChange::Pan(0.0, 0.0),
        });
        self.send(Command::Bus {
            bus,
            change: BusChange::Mute(false),
        });
        self.send(Command::Bus {
            bus,
            change: BusChange::VoiceLimit(u32::MAX),
        });
        self.compile_and_send();
        Ok(BusId(bus))
    }

    /// Removes a bus with its effects and sends. Its children move to its parent; voices
    /// still playing on it continue on the master.
    pub fn remove_bus(&mut self, bus: BusId) -> Result<(), AudioError> {
        if bus == BusId::MASTER {
            return Err(AudioError::Master);
        }
        let node = self
            .graph
            .buses
            .get_mut(usize::from(bus.0))
            .and_then(Option::take)
            .ok_or(AudioError::Unknown("bus"))?;
        for child in self.graph.buses.iter_mut().flatten() {
            if child.parent == bus.0 {
                child.parent = node.parent;
            }
        }
        for &slot in &node.effects {
            self.graph.effects[slot as usize] = None;
            self.effect_generations[slot as usize] += 1;
            self.send(Command::RemoveEffect { slot });
        }
        for (i, send) in self.graph.sends.iter_mut().enumerate() {
            if send
                .as_ref()
                .is_some_and(|s| s.from == bus.0 || s.to == bus.0)
            {
                *send = None;
                self.send_generations[i] += 1;
            }
        }
        for effect in self.graph.effects.iter_mut().flatten() {
            if effect.sidechain == bus.0 {
                effect.sidechain = NO_BUS;
            }
        }
        self.compile_and_send();
        Ok(())
    }

    /// Moves `bus` under `parent`.
    pub fn set_bus_parent(&mut self, bus: BusId, parent: BusId) -> Result<(), AudioError> {
        if bus == BusId::MASTER {
            return Err(AudioError::Master);
        }
        if self.graph.bus(parent.0).is_none() {
            return Err(AudioError::Unknown("bus"));
        }
        let node = self
            .graph
            .buses
            .get_mut(usize::from(bus.0))
            .and_then(Option::as_mut)
            .ok_or(AudioError::Unknown("bus"))?;
        let old = core::mem::replace(&mut node.parent, parent.0);
        if !self.compile_and_send() {
            if let Some(node) = self.graph.buses[usize::from(bus.0)].as_mut() {
                node.parent = old;
            }
            return Err(AudioError::Cycle);
        }
        Ok(())
    }

    /// The bus called `name`.
    pub fn bus_by_name(&self, name: &str) -> Option<BusId> {
        self.graph
            .buses
            .iter()
            .position(|b| b.as_ref().is_some_and(|b| b.name == name))
            .map(|i| BusId(i as u16))
    }

    /// The bus's name.
    pub fn bus_name(&self, bus: BusId) -> Option<&str> {
        self.graph.bus(bus.0).map(|b| b.name.as_str())
    }

    fn bus_command(&mut self, bus: BusId, change: BusChange) {
        if self.graph.bus(bus.0).is_some() {
            self.send(Command::Bus { bus: bus.0, change });
        }
    }

    /// Changes the bus's volume over `ramp` seconds.
    pub fn set_bus_gain(&mut self, bus: BusId, gain: f32, ramp: f32) {
        self.bus_command(bus, BusChange::Gain(gain, ramp));
    }

    /// Changes the bus's balance (-1..1) over `ramp` seconds.
    pub fn set_bus_pan(&mut self, bus: BusId, pan: f32, ramp: f32) {
        self.bus_command(bus, BusChange::Pan(pan, ramp));
    }

    /// Mutes or unmutes the bus. Voices on a muted bus become virtual (not mixed).
    pub fn set_bus_mute(&mut self, bus: BusId, muted: bool) {
        self.bus_command(bus, BusChange::Mute(muted));
    }

    /// Limits the voices mixed on this bus at once; the least important become virtual.
    pub fn set_bus_voice_limit(&mut self, bus: BusId, limit: Option<u32>) {
        self.bus_command(bus, BusChange::VoiceLimit(limit.unwrap_or(u32::MAX)));
    }

    /// Adds a send from `from` to `to` with `gain`.
    pub fn add_send(
        &mut self,
        from: BusId,
        to: BusId,
        gain: f32,
        tap: SendTap,
    ) -> Result<SendId, AudioError> {
        if self.graph.bus(from.0).is_none() || self.graph.bus(to.0).is_none() {
            return Err(AudioError::Unknown("bus"));
        }
        if from == to {
            return Err(AudioError::Cycle);
        }
        let node = SendNode {
            from: from.0,
            to: to.0,
            pre_fader: tap == SendTap::PreFader,
        };
        let index = match self.graph.sends.iter().position(Option::is_none) {
            Some(i) => i,
            None if self.graph.sends.len() < self.send_limit => {
                self.graph.sends.push(None);
                self.send_generations.push(0);
                self.graph.sends.len() - 1
            }
            None => return Err(AudioError::TooMany("send")),
        };
        self.graph.sends[index] = Some(node);
        if !self.compile_and_send() {
            self.graph.sends[index] = None;
            return Err(AudioError::Cycle);
        }
        self.send(Command::SendGain {
            send: index as u32,
            gain,
            ramp: 0.0,
        });
        Ok(SendId {
            index: index as u32,
            generation: self.send_generations[index],
        })
    }

    fn send_node(&self, send: SendId) -> Option<&SendNode> {
        (self.send_generations.get(send.index as usize) == Some(&send.generation))
            .then(|| self.graph.sends[send.index as usize].as_ref())
            .flatten()
    }

    /// Changes a send's gain over `ramp` seconds.
    pub fn set_send_gain(&mut self, send: SendId, gain: f32, ramp: f32) {
        if self.send_node(send).is_some() {
            self.send(Command::SendGain {
                send: send.index,
                gain,
                ramp,
            });
        }
    }

    /// Removes a send.
    pub fn remove_send(&mut self, send: SendId) -> Result<(), AudioError> {
        if self.send_node(send).is_none() {
            return Err(AudioError::Unknown("send"));
        }
        self.graph.sends[send.index as usize] = None;
        self.send_generations[send.index as usize] += 1;
        self.compile_and_send();
        Ok(())
    }

    /// Appends `effect` to the end of the bus's effect chain.
    pub fn add_effect<E: Effect>(&mut self, bus: BusId, effect: E) -> Result<EffectId, AudioError> {
        self.add_boxed_effect(bus, Box::new(effect))
    }

    /// Like [`Audio::add_effect`] for an effect that is already boxed (plugins, editor).
    pub fn add_boxed_effect(
        &mut self,
        bus: BusId,
        mut effect: Box<dyn Effect>,
    ) -> Result<EffectId, AudioError> {
        if self.graph.bus(bus.0).is_none() {
            return Err(AudioError::Unknown("bus"));
        }
        let index = match self.graph.effects.iter().position(Option::is_none) {
            Some(i) => i,
            None if self.graph.effects.len() < self.effect_limit => {
                self.graph.effects.push(None);
                self.effect_generations.push(0);
                self.graph.effects.len() - 1
            }
            None => return Err(AudioError::TooMany("effect")),
        };
        let sample_rate = self.shared.sample_rate.load(Ordering::Relaxed);
        effect.prepare(sample_rate);
        self.graph.effects[index] = Some(EffectNode {
            bus: bus.0,
            sidechain: NO_BUS,
            bypassed: false,
        });
        if let Some(node) = self.graph.buses[usize::from(bus.0)].as_mut() {
            node.effects.push(index as u32);
        }
        let generation = self.effect_generations[index];
        // The effect must exist on the audio side before a schedule refers to it.
        self.send(Command::AddEffect {
            slot: index as u32,
            generation,
            effect,
            sample_rate,
        });
        self.compile_and_send();
        Ok(EffectId {
            index: index as u32,
            generation,
        })
    }

    fn effect_node(&self, effect: EffectId) -> Option<&EffectNode> {
        (self.effect_generations.get(effect.index as usize) == Some(&effect.generation))
            .then(|| self.graph.effects[effect.index as usize].as_ref())
            .flatten()
    }

    /// Removes an effect; it is freed on the game thread after the audio thread lets go.
    pub fn remove_effect(&mut self, effect: EffectId) -> Result<(), AudioError> {
        let bus = self
            .effect_node(effect)
            .ok_or(AudioError::Unknown("effect"))?
            .bus;
        self.graph.effects[effect.index as usize] = None;
        self.effect_generations[effect.index as usize] += 1;
        if let Some(node) = self.graph.buses[usize::from(bus)].as_mut() {
            node.effects.retain(|&e| e != effect.index);
        }
        // Stop referring to it before it goes away.
        self.compile_and_send();
        self.send(Command::RemoveEffect { slot: effect.index });
        Ok(())
    }

    /// Moves an effect to place `index` in its bus's chain (0: first; past the end: last).
    /// Its state goes with it: a reverb's tail keeps ringing.
    pub fn move_effect(&mut self, effect: EffectId, index: usize) -> Result<(), AudioError> {
        let bus = self
            .effect_node(effect)
            .ok_or(AudioError::Unknown("effect"))?
            .bus;
        let node = self.graph.buses[usize::from(bus)]
            .as_mut()
            .ok_or(AudioError::Unknown("bus"))?;
        let Some(at) = node.effects.iter().position(|&e| e == effect.index) else {
            return Err(AudioError::Unknown("effect"));
        };
        let to = index.min(node.effects.len() - 1);
        if at != to {
            let slot = node.effects.remove(at);
            node.effects.insert(to, slot);
            self.compile_and_send();
        }
        Ok(())
    }

    /// Leaves an effect out of the mix (`true`) or puts it back. A bypassed effect costs
    /// nothing; coming back, its tails and envelopes start from silence.
    pub fn set_effect_bypass(
        &mut self,
        effect: EffectId,
        bypassed: bool,
    ) -> Result<(), AudioError> {
        if self.effect_node(effect).is_none() {
            return Err(AudioError::Unknown("effect"));
        }
        let node = self.graph.effects[effect.index as usize]
            .as_mut()
            .ok_or(AudioError::Unknown("effect"))?;
        if node.bypassed == bypassed {
            return Ok(());
        }
        node.bypassed = bypassed;
        if !bypassed {
            // Cleared before the schedule that runs it again arrives.
            self.send(Command::ResetEffect { slot: effect.index });
        }
        self.compile_and_send();
        Ok(())
    }

    /// The most an effect lowered the gain since the last call, in dB (0 or more): a
    /// compressor's or a limiter's gain reduction, for its meter. A read takes it.
    pub fn take_reduction(&self, effect: EffectId) -> f32 {
        if self.effect_node(effect).is_none() {
            return 0.0;
        }
        self.shared.take_reduction(effect.index as usize)
    }

    /// Sets an effect parameter (indices are the effect's associated constants).
    pub fn set_effect_param(&mut self, effect: EffectId, index: u32, value: f32) {
        if self.effect_node(effect).is_some() {
            self.send(Command::EffectParam {
                slot: effect.index,
                index,
                value,
            });
        }
    }

    /// Keys the effect by another bus's signal (for ducking), or by its own input with
    /// `None`.
    pub fn set_sidechain(
        &mut self,
        effect: EffectId,
        source: Option<BusId>,
    ) -> Result<(), AudioError> {
        if self.effect_node(effect).is_none() {
            return Err(AudioError::Unknown("effect"));
        }
        let source = match source {
            Some(bus) if self.graph.bus(bus.0).is_none() => {
                return Err(AudioError::Unknown("bus"));
            }
            Some(bus) => bus.0,
            None => NO_BUS,
        };
        let node = self.graph.effects[effect.index as usize]
            .as_mut()
            .ok_or(AudioError::Unknown("effect"))?;
        let old = core::mem::replace(&mut node.sidechain, source);
        if !self.compile_and_send() {
            if let Some(node) = self.graph.effects[effect.index as usize].as_mut() {
                node.sidechain = old;
            }
            return Err(AudioError::Cycle);
        }
        Ok(())
    }

    /// The mixer clock as of the audio thread's last block.
    pub fn clock(&self) -> AudioClock {
        AudioClock {
            frames: self.shared.frames.load(Ordering::Relaxed),
            sample_rate: self.shared.sample_rate.load(Ordering::Relaxed),
        }
    }

    /// Peak level of the bus per channel since the last call (linear, after the fader).
    pub fn take_peak(&self, bus: BusId) -> [f32; 2] {
        [
            self.shared.take_peak(bus.index(), 0),
            self.shared.take_peak(bus.index(), 1),
        ]
    }

    /// Render blocks in which a stream voice ran out of decoded audio (and paused until
    /// the decoder caught up), since the start. Stays 0 unless the disk or the stream
    /// thread falls behind; raise [`AudioConfig::stream_buffer_ms`] if it grows.
    pub fn stream_underruns(&self) -> u64 {
        self.shared.stream_underruns.load(Ordering::Relaxed)
    }

    /// Decode errors in playing streams since the start (a stream ends at its first).
    pub fn stream_errors(&self) -> u64 {
        self.stream_errors.load(Ordering::Relaxed)
    }

    /// `(mixed, virtual)` voices at the audio thread's last render call.
    pub fn voice_counts(&self) -> (u32, u32) {
        (
            self.shared.real_voices.load(Ordering::Relaxed),
            self.shared.virtual_voices.load(Ordering::Relaxed),
        )
    }

    /// Turns opt-in per-bus and per-effect DSP timing on or off on the audio thread.
    ///
    /// When off (the default), the audio thread checks a single relaxed atomic flag per
    /// render call and performs zero timer reads.
    pub fn set_profiling(&mut self, enabled: bool) {
        self.shared.profiling.store(enabled, Ordering::Release);
    }

    /// Whether opt-in DSP timing is enabled.
    pub fn is_profiling(&self) -> bool {
        self.shared.profiling.load(Ordering::Relaxed)
    }

    /// Takes a consistent interval of per-bus and per-effect DSP timings into `out`,
    /// reusing `out`'s vector capacities (zero steady-state allocations).
    ///
    /// Returns `true` when `out` was updated with a completed interval, or `false` if the
    /// audio thread is currently mid-`render()` on the swapped bank (non-blocking: call
    /// again on the next frame to finish draining the same bank).
    pub fn take_dsp_profile(&mut self, out: &mut AudioDspProfile) -> bool {
        let bank_idx = if let Some((idx, odd_epoch)) = self.draining_bank {
            if self.shared.audio_epoch.load(Ordering::SeqCst) == odd_epoch {
                return false;
            }
            self.draining_bank = None;
            idx
        } else {
            let prev = self.shared.active_bank.fetch_xor(1, Ordering::SeqCst) & 1;
            let epoch = self.shared.audio_epoch.load(Ordering::SeqCst);
            if epoch & 1 == 1 {
                self.draining_bank = Some((prev, epoch));
                return false;
            }
            prev
        };

        let bank = &self.shared.dsp_banks[bank_idx];
        out.clear();
        out.frames = bank.frames.load(Ordering::Relaxed);
        out.blocks = bank.blocks.load(Ordering::Relaxed);
        out.sample_rate = bank.sample_rate.load(Ordering::Relaxed);

        for (bus_idx, bus_node) in self.graph.buses.iter().enumerate() {
            let Some(bus_node) = bus_node else {
                continue;
            };
            let own_ns = bank
                .bus_own_ns
                .get(bus_idx)
                .map_or(0, |v| v.load(Ordering::Relaxed));
            let mut effects_ns = 0u64;
            for &slot in &bus_node.effects {
                let s = slot as usize;
                let Some(generation) = self.effect_generations.get(s).copied() else {
                    continue;
                };
                if self.graph.effects.get(s).and_then(Option::as_ref).is_none() {
                    continue;
                }
                let expected_tag = u64::from(generation) + 1;
                let recorded_tag = bank
                    .effect_gen
                    .get(s)
                    .map_or(0, |v| v.load(Ordering::Relaxed));
                let dsp_ns = if recorded_tag == expected_tag {
                    bank.effect_ns
                        .get(s)
                        .map_or(0, |v| v.load(Ordering::Relaxed))
                } else {
                    0
                };
                effects_ns = effects_ns.saturating_add(dsp_ns);
                out.effects.push(EffectDspLoad {
                    id: EffectId {
                        index: slot,
                        generation,
                    },
                    bus: BusId(bus_idx as u16),
                    dsp_ns,
                });
            }
            out.buses.push(BusDspLoad {
                bus: BusId(bus_idx as u16),
                own_ns,
                effects_ns,
                total_ns: own_ns.saturating_add(effects_ns),
            });
        }

        bank.clear();
        true
    }
}
