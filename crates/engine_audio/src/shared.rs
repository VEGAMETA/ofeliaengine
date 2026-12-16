//! State the audio thread publishes for the game thread: the mixer clock, voice counts, bus
//! peak meters, effects' gain reduction, and opt-in lock-free DSP profiling intervals.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

/// One double-buffered DSP profiling bank.
///
/// The audio thread accumulates into `banks[active_bank]` while profiling is enabled; the
/// game thread swaps `active_bank` via a Dekker-ordered `audio_epoch` handshake so every
/// read sees a consistent interval with zero locks and zero audio-thread waiting.
pub(crate) struct DspBank {
    /// Audio sample frames rendered into this bank.
    pub(crate) frames: AtomicU64,
    /// Mixer sub-blocks processed into this bank (counted separately from `frames`).
    pub(crate) blocks: AtomicU64,
    /// Output sample rate active during this bank.
    pub(crate) sample_rate: AtomicU32,
    /// Per-bus own processing time in nanoseconds (sends, fader, meters, parent mix;
    /// excludes effect `process()` time so totals never double-count).
    pub(crate) bus_own_ns: Box<[AtomicU64]>,
    /// Per-effect-slot `process()` time in nanoseconds.
    pub(crate) effect_ns: Box<[AtomicU64]>,
    /// Tagged generation (`u64::from(gen) + 1`, or `0` if unrecorded) of the effect slot
    /// that wrote `effect_ns[slot]`, so slot reuse never mixes generations.
    pub(crate) effect_gen: Box<[AtomicU64]>,
}

impl DspBank {
    fn new(max_buses: usize, max_effects: usize) -> Self {
        Self {
            frames: AtomicU64::new(0),
            blocks: AtomicU64::new(0),
            sample_rate: AtomicU32::new(48_000),
            bus_own_ns: (0..max_buses).map(|_| AtomicU64::new(0)).collect(),
            effect_ns: (0..max_effects).map(|_| AtomicU64::new(0)).collect(),
            effect_gen: (0..max_effects).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// Records `ns` nanoseconds for effect `slot` of `generation`. If a new generation
    /// reused `slot` within the same interval, resets the slot's counter so the old
    /// effect's time is never attributed to the new one.
    #[inline]
    pub(crate) fn record_effect(&self, slot: usize, generation: u32, ns: u64) {
        let Some(gen_cell) = self.effect_gen.get(slot) else {
            return;
        };
        let Some(ns_cell) = self.effect_ns.get(slot) else {
            return;
        };
        let tag = u64::from(generation) + 1;
        if gen_cell.load(Ordering::Relaxed) != tag {
            ns_cell.store(ns, Ordering::Relaxed);
            gen_cell.store(tag, Ordering::Relaxed);
        } else {
            ns_cell.fetch_add(ns, Ordering::Relaxed);
        }
    }

    /// Clears every counter in this bank (called on the game thread while it owns the bank).
    pub(crate) fn clear(&self) {
        self.frames.store(0, Ordering::Relaxed);
        self.blocks.store(0, Ordering::Relaxed);
        for v in &self.bus_own_ns {
            v.store(0, Ordering::Relaxed);
        }
        for v in &self.effect_ns {
            v.store(0, Ordering::Relaxed);
        }
        for v in &self.effect_gen {
            v.store(0, Ordering::Relaxed);
        }
    }
}

pub(crate) struct Shared {
    /// Frames rendered so far (the mixer clock).
    pub(crate) frames: AtomicU64,
    /// Output sample rate (0 until an output has set it; the renderer starts at 48 kHz).
    pub(crate) sample_rate: AtomicU32,
    pub(crate) real_voices: AtomicU32,
    pub(crate) virtual_voices: AtomicU32,
    /// Blocks in which a stream voice ran out of decoded frames.
    pub(crate) stream_underruns: AtomicU64,
    /// Peak per bus and channel since the game last read it, as `f32` bits (non-negative
    /// floats order like their bits, so `fetch_max` works).
    pub(crate) peaks: Box<[AtomicU32]>,
    /// Each clip voice's frame in its clip at the end of the last render call, by slot
    /// ([`crate::Audio::position`]). The game thread writes a slot's start before the voice
    /// plays; the audio thread writes it only while the voice is active.
    pub(crate) positions: Box<[AtomicU64]>,
    /// The most gain reduction in dB each effect slot made since the game last read it,
    /// as `f32` bits (as the peaks).
    pub(crate) reductions: Box<[AtomicU32]>,
    /// Opt-in flag enabling per-bus and per-effect DSP timing on the audio thread.
    pub(crate) profiling: AtomicBool,
    /// Index (`0` or `1`) of the bank the audio thread accumulates DSP timings into.
    pub(crate) active_bank: AtomicUsize,
    /// Odd while the audio thread is inside a profiled `render()` call; even otherwise.
    /// Paired with `active_bank` under `SeqCst` ordering for wait-free bank handoff.
    pub(crate) audio_epoch: AtomicU64,
    /// Double-buffered DSP profiling banks.
    pub(crate) dsp_banks: [DspBank; 2],
}

impl Shared {
    pub(crate) fn new(max_buses: usize, max_voices: usize, max_effects: usize) -> Self {
        Self {
            frames: AtomicU64::new(0),
            sample_rate: AtomicU32::new(48_000),
            real_voices: AtomicU32::new(0),
            virtual_voices: AtomicU32::new(0),
            stream_underruns: AtomicU64::new(0),
            peaks: (0..max_buses * 2).map(|_| AtomicU32::new(0)).collect(),
            positions: (0..max_voices).map(|_| AtomicU64::new(0)).collect(),
            reductions: (0..max_effects).map(|_| AtomicU32::new(0)).collect(),
            profiling: AtomicBool::new(false),
            active_bank: AtomicUsize::new(0),
            audio_epoch: AtomicU64::new(0),
            dsp_banks: [
                DspBank::new(max_buses, max_effects),
                DspBank::new(max_buses, max_effects),
            ],
        }
    }

    #[inline]
    pub(crate) fn raise_reduction(&self, slot: usize, db: f32) {
        if let Some(r) = self.reductions.get(slot) {
            r.fetch_max(db.max(0.0).to_bits(), Ordering::Relaxed);
        }
    }

    pub(crate) fn take_reduction(&self, slot: usize) -> f32 {
        self.reductions
            .get(slot)
            .map_or(0.0, |r| f32::from_bits(r.swap(0, Ordering::Relaxed)))
    }

    #[inline]
    pub(crate) fn raise_peak(&self, bus: usize, channel: usize, peak: f32) {
        if let Some(p) = self.peaks.get(bus * 2 + channel) {
            p.fetch_max(peak.max(0.0).to_bits(), Ordering::Relaxed);
        }
    }

    pub(crate) fn take_peak(&self, bus: usize, channel: usize) -> f32 {
        self.peaks
            .get(bus * 2 + channel)
            .map_or(0.0, |p| f32::from_bits(p.swap(0, Ordering::Relaxed)))
    }
}
