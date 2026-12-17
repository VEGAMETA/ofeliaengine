//! The built-in editor profiler (ADR 0107 E6-5 & E14.1; CLAUDE.md §14):
//!
//! - 240-frame pre-allocated ring buffer (`FrameSnapshot`) with exact CPU/GPU frame-number
//!   binding (`RenderGraph::gpu_times_frame`), Pause/Resume, and click-to-inspect frame
//!   selection.
//! - Per-viewport GPU pass grouping (`RenderGraph::gpu_scope_label`), async-compute overlap
//!   awareness (`RenderGraph::gpu_frame_time`), and overflow counters (`+N omitted`).
//! - 3D (Jolt) and 2D (Box2D) physics step timing and body/contact/sensor counts.
//! - Interval-based opt-in audio DSP load (per-bus and per-effect/plugin) and Luau script
//!   hook profiling.
//! - Zero heap allocations in steady state (both when closed and when open).

use core::fmt::Write as _;
use engine_app::scripts::{ScriptProfile, Scripts};
use engine_app::{AudioProfile, FrameReport, Physics2dStats, Player};
use engine_physics::PhysicsStats;
use engine_render::graph::{PassTime, QueueKind, RenderGraph};
use std::time::{Duration, Instant};

/// Frames retained in the timeline ring buffer (ADR 0107 E14.1).
pub(crate) const FRAMES: usize = 240;
/// CPU stages stored per frame snapshot.
pub(crate) const MAX_STAGES: usize = 16;
/// Distinct GPU scopes (viewports) stored per frame snapshot.
pub(crate) const MAX_SCOPES: usize = 8;
/// Distinct `(scope, pass_name, queue)` entries stored per frame snapshot.
pub(crate) const MAX_PASSES: usize = 24;
/// Rows listed in the compact Overview (`All`) columns.
pub(crate) const LISTED: usize = 9;
/// Rows listed in the expanded single-subsystem tabs (`GPU`, `Audio`, `Scripts`).
pub(crate) const LISTED_DETAIL: usize = 18;
/// Sampling interval for scripts and audio DSP load.
const INTERVAL: Duration = Duration::from_millis(500);

/// Sub-tabs inside the Profiler panel.
pub(crate) const PROFILER_TABS: [&str; 5] = ["All", "GPU", "Physics", "Audio", "Scripts"];

/// 60 Hz frame budget in milliseconds.
pub(crate) const BUDGET_60_MS: f32 = 1000.0 / 60.0;
/// 120 Hz frame budget in milliseconds.
pub(crate) const BUDGET_120_MS: f32 = 1000.0 / 120.0;

/// Exact byte size of the pre-allocated 240-frame ring buffer.
pub const RING_BYTES: usize = core::mem::size_of::<[FrameSnapshot; FRAMES]>();

/// One rendered key/value row owned by [`ProfilerText`] and reused across frames without
/// reallocating its [`String`] buffers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfilerRow {
    /// Left-hand label (stage name, pass name, viewport, bus, effect, script).
    pub label: String,
    /// Right-hand formatted measurement (`120 µs`, `1.2% · 64 µs/blk`, ...).
    pub value: String,
}

/// One bar in the 240-frame timeline graph.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ProfilerBar {
    /// CPU time as a fraction of the graph's vertical scale (`0..=1`).
    pub cpu: f32,
    /// GPU time as a fraction of the graph's vertical scale (`0..=1`, `0` if pending).
    pub gpu: f32,
    /// Whether CPU or GPU exceeded the 60 Hz budget (16.67 ms).
    pub over_60: bool,
    /// Whether CPU or GPU exceeded the 120 Hz budget (8.33 ms).
    pub over_120: bool,
    /// Whether this bar is the currently inspected frame.
    pub selected: bool,
}

/// Reusable list of [`ProfilerRow`]s that retains every row's [`String`] capacity across
/// `clear()` calls so steady-state updates allocate nothing.
#[derive(Debug, Default)]
pub(crate) struct RowBuf {
    rows: Vec<ProfilerRow>,
    len: usize,
}

impl RowBuf {
    pub(crate) fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn push_slot(&mut self) -> &mut ProfilerRow {
        if self.len == self.rows.len() {
            self.rows.push(ProfilerRow {
                label: String::with_capacity(64),
                value: String::with_capacity(64),
            });
        }
        let row = &mut self.rows[self.len];
        row.label.clear();
        row.value.clear();
        self.len += 1;
        row
    }

    pub(crate) fn as_slice(&self) -> &[ProfilerRow] {
        &self.rows[..self.len]
    }
}

/// Which viewport's GPU passes are shown in the GPU sub-tab.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ViewportFilter {
    /// Show passes from every viewport together.
    #[default]
    All,
    /// Show only passes belonging to `Some(scope_id)` or unscoped (`None` = Frame / Shared).
    Scope(Option<u32>),
}

/// One viewport / render-graph scope summary stored inside a [`FrameSnapshot`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct ScopeSummary {
    /// `None` for passes outside any `begin_scope` (`Frame / Shared`).
    pub(crate) id: Option<u32>,
    label: [u8; 32],
    label_len: u8,
    /// Sum of pass `gpu_us` inside this scope (may exceed frame wall time with async overlap).
    pub(crate) gpu_us: f32,
    pub(crate) pass_count: u16,
    pub(crate) async_compute: bool,
}

impl Default for ScopeSummary {
    fn default() -> Self {
        Self {
            id: None,
            label: [0; 32],
            label_len: 0,
            gpu_us: 0.0,
            pass_count: 0,
            async_compute: false,
        }
    }
}

impl ScopeSummary {
    fn from_label(id: Option<u32>, text: &str) -> Self {
        let mut label = [0u8; 32];
        let mut len = text.len().min(label.len());
        while len > 0 && !text.is_char_boundary(len) {
            len -= 1;
        }
        label[..len].copy_from_slice(&text.as_bytes()[..len]);
        Self {
            id,
            label,
            label_len: len as u8,
            gpu_us: 0.0,
            pass_count: 0,
            async_compute: false,
        }
    }

    pub(crate) fn label(&self) -> &str {
        core::str::from_utf8(&self.label[..usize::from(self.label_len)]).unwrap_or("")
    }
}

/// One aggregated GPU pass entry stored inside a [`FrameSnapshot`].
#[derive(Debug, Clone, Copy)]
pub(crate) struct PassSummary {
    pub(crate) name: &'static str,
    /// Index into `FrameSnapshot::scopes`, or `u8::MAX` if its scope overflowed.
    pub(crate) scope_idx: u8,
    pub(crate) async_compute: bool,
    pub(crate) gpu_us: f32,
    pub(crate) count: u16,
}

impl Default for PassSummary {
    fn default() -> Self {
        Self {
            name: "",
            scope_idx: u8::MAX,
            async_compute: false,
            gpu_us: 0.0,
            count: 0,
        }
    }
}

/// Complete fixed-size snapshot of one frame in the 240-frame ring buffer.
#[derive(Debug, Clone, Copy)]
pub(crate) struct FrameSnapshot {
    pub(crate) frame_number: u64,
    pub(crate) cpu_ms: f32,
    /// Overall GPU frame time from `RenderGraph::gpu_frame_time()` (accounts for async overlap).
    pub(crate) gpu_ms: Option<f32>,
    /// True when any pass in this frame executed on `QueueKind::AsyncCompute`.
    pub(crate) gpu_async_overlap: bool,
    /// Whether GPU timestamps have arrived for this frame.
    pub(crate) has_gpu: bool,
    pub(crate) stages: [(&'static str, f32); MAX_STAGES],
    pub(crate) stages_len: u8,
    pub(crate) ticks: u32,
    pub(crate) physics3d_us: f32,
    pub(crate) physics2d_us: f32,
    pub(crate) physics3d: Option<PhysicsStats>,
    pub(crate) physics2d: Option<Physics2dStats>,
    pub(crate) scopes: [ScopeSummary; MAX_SCOPES],
    pub(crate) scopes_len: u8,
    pub(crate) scopes_omitted: u16,
    pub(crate) passes: [PassSummary; MAX_PASSES],
    pub(crate) passes_len: u8,
    pub(crate) passes_omitted: u16,
}

impl Default for FrameSnapshot {
    fn default() -> Self {
        Self {
            frame_number: 0,
            cpu_ms: 0.0,
            gpu_ms: None,
            gpu_async_overlap: false,
            has_gpu: false,
            stages: [("", 0.0); MAX_STAGES],
            stages_len: 0,
            ticks: 0,
            physics3d_us: 0.0,
            physics2d_us: 0.0,
            physics3d: None,
            physics2d: None,
            scopes: [ScopeSummary::default(); MAX_SCOPES],
            scopes_len: 0,
            scopes_omitted: 0,
            passes: [PassSummary::default(); MAX_PASSES],
            passes_len: 0,
            passes_omitted: 0,
        }
    }
}

impl FrameSnapshot {
    fn attach_gpu_sorted<'a, F>(
        &mut self,
        passes: &[PassTime],
        gpu_us: Option<f32>,
        mut label_of: F,
    ) where
        F: FnMut(u32) -> Option<&'a str>,
    {
        self.gpu_ms = gpu_us.map(|us| us / 1e3);
        self.has_gpu = gpu_us.is_some() || !passes.is_empty();
        self.gpu_async_overlap = false;
        self.scopes_len = 0;
        self.scopes_omitted = 0;
        self.passes_len = 0;
        self.passes_omitted = 0;

        for pass in passes {
            let is_async = pass.queue == QueueKind::AsyncCompute;
            self.gpu_async_overlap |= is_async;

            let scope_idx = match (0..usize::from(self.scopes_len))
                .find(|&i| self.scopes[i].id == pass.scope)
            {
                Some(i) => i as u8,
                None if usize::from(self.scopes_len) < MAX_SCOPES => {
                    let i = usize::from(self.scopes_len);
                    let text = match pass.scope {
                        Some(id) => label_of(id).unwrap_or("Viewport"),
                        None => "Frame / Shared",
                    };
                    self.scopes[i] = ScopeSummary::from_label(pass.scope, text);
                    self.scopes_len += 1;
                    i as u8
                }
                None => {
                    self.scopes_omitted = self.scopes_omitted.saturating_add(1);
                    u8::MAX
                }
            };
            if let Some(scope) = self.scopes.get_mut(usize::from(scope_idx)) {
                scope.gpu_us += pass.gpu_us;
                scope.pass_count = scope.pass_count.saturating_add(1);
                scope.async_compute |= is_async;
            }

            let existing = (0..usize::from(self.passes_len)).find(|&i| {
                let p = &self.passes[i];
                p.name == pass.name && p.scope_idx == scope_idx && p.async_compute == is_async
            });
            match existing {
                Some(i) => {
                    self.passes[i].gpu_us += pass.gpu_us;
                    self.passes[i].count = self.passes[i].count.saturating_add(1);
                }
                None if usize::from(self.passes_len) < MAX_PASSES => {
                    let i = usize::from(self.passes_len);
                    self.passes[i] = PassSummary {
                        name: pass.name,
                        scope_idx,
                        async_compute: is_async,
                        gpu_us: pass.gpu_us,
                        count: 1,
                    };
                    self.passes_len += 1;
                }
                None => {
                    self.passes_omitted = self.passes_omitted.saturating_add(1);
                }
            }
        }

        // Sort scopes heaviest first while keeping `pass.scope_idx` pointing at the same scope.
        let n_scopes = usize::from(self.scopes_len);
        let mut order = [0u8; MAX_SCOPES];
        for (i, slot) in order.iter_mut().enumerate().take(n_scopes) {
            *slot = i as u8;
        }
        order[..n_scopes].sort_unstable_by(|&a, &b| {
            self.scopes[usize::from(b)]
                .gpu_us
                .partial_cmp(&self.scopes[usize::from(a)].gpu_us)
                .unwrap_or(core::cmp::Ordering::Equal)
        });
        let mut sorted_scopes = [ScopeSummary::default(); MAX_SCOPES];
        let mut remap = [u8::MAX; MAX_SCOPES];
        for (new_idx, &old_idx) in order[..n_scopes].iter().enumerate() {
            sorted_scopes[new_idx] = self.scopes[usize::from(old_idx)];
            remap[usize::from(old_idx)] = new_idx as u8;
        }
        self.scopes[..n_scopes].copy_from_slice(&sorted_scopes[..n_scopes]);
        for pass in &mut self.passes[..usize::from(self.passes_len)] {
            if let Some(&mapped) = remap.get(usize::from(pass.scope_idx)) {
                pass.scope_idx = mapped;
            }
        }
        self.passes[..usize::from(self.passes_len)].sort_unstable_by(|a, b| {
            b.gpu_us
                .partial_cmp(&a.gpu_us)
                .unwrap_or(core::cmp::Ordering::Equal)
        });
    }

    pub(crate) fn scopes(&self) -> &[ScopeSummary] {
        &self.scopes[..usize::from(self.scopes_len)]
    }

    pub(crate) fn passes(&self) -> &[PassSummary] {
        &self.passes[..usize::from(self.passes_len)]
    }

    pub(crate) fn stages(&self) -> &[(&'static str, f32)] {
        &self.stages[..usize::from(self.stages_len)]
    }
}

/// Formatted text & bars for the Profiler panel, reusing every `String` and `Vec` allocation
/// across frames so steady-state updates perform zero heap allocations.
pub(crate) struct ProfilerText {
    pub(crate) header: String,
    pub(crate) gpu_note: String,
    pub(crate) audio_header: String,
    pub(crate) scripts_header: String,
    pub(crate) bars: Vec<ProfilerBar>,
    pub(crate) budget_60_frac: f32,
    pub(crate) budget_120_frac: f32,
    pub(crate) stages: RowBuf,
    pub(crate) viewports: RowBuf,
    pub(crate) viewport_filters: Vec<ViewportFilter>,
    pub(crate) active_viewport: usize,
    pub(crate) passes: RowBuf,
    pub(crate) physics3d: RowBuf,
    pub(crate) physics2d: RowBuf,
    pub(crate) audio_buses: RowBuf,
    pub(crate) audio_effects: RowBuf,
    pub(crate) scripts: RowBuf,
}

impl Default for ProfilerText {
    fn default() -> Self {
        Self {
            header: String::with_capacity(128),
            gpu_note: String::with_capacity(128),
            audio_header: String::with_capacity(192),
            scripts_header: String::with_capacity(128),
            bars: Vec::with_capacity(FRAMES),
            budget_60_frac: 0.0,
            budget_120_frac: 0.0,
            stages: RowBuf::default(),
            viewports: RowBuf::default(),
            viewport_filters: Vec::with_capacity(MAX_SCOPES + 1),
            active_viewport: 0,
            passes: RowBuf::default(),
            physics3d: RowBuf::default(),
            physics2d: RowBuf::default(),
            audio_buses: RowBuf::default(),
            audio_effects: RowBuf::default(),
            scripts: RowBuf::default(),
        }
    }
}

impl ProfilerText {
    /// Populates every view buffer from `profile` without allocating in steady state.
    pub(crate) fn populate(&mut self, profile: &Profile) {
        let scale = profile.scale();
        self.budget_60_frac = (BUDGET_60_MS / scale).clamp(0.0, 1.0);
        self.budget_120_frac = (BUDGET_120_MS / scale).clamp(0.0, 1.0);

        let inspected = profile.inspected();
        let gpu_snap = inspected.filter(|s| s.has_gpu).or_else(|| {
            if profile.selected_frame.is_some() {
                inspected
            } else {
                profile.latest_with_gpu().or(inspected)
            }
        });

        // Header summary.
        self.header.clear();
        if let Some(snap) = inspected {
            let _ = write!(
                self.header,
                "#{} · CPU {:.2} ms",
                snap.frame_number, snap.cpu_ms
            );
            if let Some(gpu) = gpu_snap.and_then(|g| g.gpu_ms) {
                let _ = write!(self.header, " · GPU {gpu:.2} ms");
                if gpu_snap.is_some_and(|g| g.gpu_async_overlap) {
                    self.header.push_str(" (async)");
                }
            }
            let _ = write!(self.header, " · {}f", profile.len());
            if profile.paused {
                self.header.push_str(" · PAUSED");
            }
        } else {
            self.header.push_str("No frame measured yet");
        }

        // Timeline bars, oldest first.
        self.bars.clear();
        let selected_num = inspected.map(|s| s.frame_number);
        for i in 0..profile.len {
            let snap = profile.at(i);
            let gpu_ms = snap.gpu_ms.unwrap_or(0.0);
            let peak = snap.cpu_ms.max(gpu_ms);
            self.bars.push(ProfilerBar {
                cpu: (snap.cpu_ms / scale).clamp(0.0, 1.0),
                gpu: (gpu_ms / scale).clamp(0.0, 1.0),
                over_60: peak > BUDGET_60_MS,
                over_120: peak > BUDGET_120_MS,
                selected: profile.selected_frame.is_some()
                    && Some(snap.frame_number) == selected_num,
            });
        }

        // CPU stages.
        self.stages.clear();
        if let Some(snap) = inspected {
            let limit = if profile.tab == 0 { LISTED } else { MAX_STAGES };
            for &(name, us) in snap.stages().iter().take(limit) {
                let row = self.stages.push_slot();
                row.label.push_str(name);
                let _ = write!(row.value, "{us:.0} µs");
            }
        }

        // GPU viewports & passes.
        self.gpu_note.clear();
        self.viewports.clear();
        self.viewport_filters.clear();
        self.active_viewport = 0;
        self.passes.clear();
        if let Some(gsnap) = gpu_snap {
            if let Some(gpu_ms) = gsnap.gpu_ms {
                let _ = write!(
                    self.gpu_note,
                    "Frame #{} · {gpu_ms:.2} ms",
                    gsnap.frame_number
                );
                if gsnap.gpu_async_overlap {
                    self.gpu_note.push_str(" (async overlap)");
                }
            } else {
                self.gpu_note.push_str("GPU timestamps unavailable");
            }

            // First viewport entry: All viewports.
            self.viewport_filters.push(ViewportFilter::All);
            {
                let row = self.viewports.push_slot();
                row.label.push_str("All viewports");
                if let Some(gpu_ms) = gsnap.gpu_ms {
                    let _ = write!(row.value, "{gpu_ms:.2} ms");
                }
            }
            for scope in gsnap.scopes() {
                let filter = ViewportFilter::Scope(scope.id);
                let idx = self.viewport_filters.len();
                self.viewport_filters.push(filter);
                if profile.viewport_filter == filter {
                    self.active_viewport = idx;
                }
                let row = self.viewports.push_slot();
                row.label.push_str(scope.label());
                if scope.async_compute {
                    row.label.push_str(" [async]");
                }
                let _ = write!(row.value, "{:.0} µs ({})", scope.gpu_us, scope.pass_count);
            }
            if gsnap.scopes_omitted > 0 {
                let row = self.viewports.push_slot();
                let _ = write!(row.label, "+{} omitted viewports", gsnap.scopes_omitted);
            }

            // Passes filtered by active viewport (or all in Overview).
            let filter = if profile.tab == 1 {
                profile.viewport_filter
            } else {
                ViewportFilter::All
            };
            let pass_limit = if profile.tab == 0 {
                LISTED
            } else {
                LISTED_DETAIL
            };
            let mut matched = 0usize;
            let mut shown = 0usize;
            for pass in gsnap.passes() {
                let scope = gsnap.scopes().get(usize::from(pass.scope_idx));
                let scope_id = scope.map(|s| s.id);
                let keep = match filter {
                    ViewportFilter::All => true,
                    ViewportFilter::Scope(wanted) => scope_id == Some(wanted),
                };
                if !keep {
                    continue;
                }
                matched += 1;
                if shown >= pass_limit {
                    continue;
                }
                shown += 1;
                let row = self.passes.push_slot();
                if matches!(filter, ViewportFilter::All)
                    && let Some(scope) = scope
                {
                    row.label.push_str(scope.label());
                    row.label.push_str(": ");
                }
                row.label.push_str(pass.name);
                if pass.async_compute {
                    row.label.push_str(" [async]");
                }
                if pass.count > 1 {
                    let _ = write!(row.value, "{:.0} µs ({})", pass.gpu_us, pass.count);
                } else {
                    let _ = write!(row.value, "{:.0} µs", pass.gpu_us);
                }
            }
            let hidden = matched.saturating_sub(shown) + usize::from(gsnap.passes_omitted);
            if hidden > 0 {
                let row = self.passes.push_slot();
                let _ = write!(row.label, "+{hidden} more passes");
            }
        }

        // Physics 3D and 2D (separate).
        self.physics3d.clear();
        self.physics2d.clear();
        if let Some(snap) = inspected {
            {
                let row = self.physics3d.push_slot();
                row.label.push_str("step (in simulate)");
                let _ = write!(
                    row.value,
                    "{:.0} µs ({} ticks)",
                    snap.physics3d_us, snap.ticks
                );
            }
            if let Some(p3) = snap.physics3d {
                let row = self.physics3d.push_slot();
                row.label.push_str("bodies (active)");
                let _ = write!(row.value, "{} ({})", p3.bodies, p3.active_bodies);
                let row = self.physics3d.push_slot();
                row.label.push_str("contact events");
                let _ = write!(row.value, "{}", p3.contact_events);
                let row = self.physics3d.push_slot();
                row.label.push_str("step threads");
                let _ = write!(row.value, "{}", p3.step_threads);
            } else {
                let row = self.physics3d.push_slot();
                row.label.push_str("3D world");
                row.value.push_str("inactive");
            }

            {
                let row = self.physics2d.push_slot();
                row.label.push_str("step (in simulate)");
                let _ = write!(
                    row.value,
                    "{:.0} µs ({} ticks)",
                    snap.physics2d_us, snap.ticks
                );
            }
            if let Some(p2) = snap.physics2d {
                let row = self.physics2d.push_slot();
                row.label.push_str("bodies (awake)");
                let _ = write!(row.value, "{} ({})", p2.bodies, p2.awake_bodies);
                let row = self.physics2d.push_slot();
                row.label.push_str("contact begins");
                let _ = write!(row.value, "{}", p2.contact_begins);
                let row = self.physics2d.push_slot();
                row.label.push_str("sensor events");
                let _ = write!(row.value, "{}", p2.sensor_events);
            } else {
                let row = self.physics2d.push_slot();
                row.label.push_str("2D world");
                row.value.push_str("inactive");
            }
        }

        // Audio DSP (interval-based, clearly labeled).
        self.audio_header.clear();
        self.audio_buses.clear();
        self.audio_effects.clear();
        let a = &profile.audio;
        if profile.audio_ready && a.active {
            let _ = write!(
                self.audio_header,
                "{} ms interval · {} frames / {} blocks · voices {} real / {} virt · p50 {} / p99 {} µs · {} underruns",
                profile.audio_interval_ms,
                a.frames,
                a.blocks,
                a.real_voices,
                a.virtual_voices,
                a.render_p50_us,
                a.render_p99_us,
                a.stream_underruns,
            );
            let bus_limit = LISTED_DETAIL;
            for bus in a.buses.iter().take(bus_limit) {
                let row = self.audio_buses.push_slot();
                row.label.push_str(&bus.name);
                let own_us = if a.blocks > 0 {
                    bus.own_ns as f64 / a.blocks as f64 / 1e3
                } else {
                    0.0
                };
                let fx_us = if a.blocks > 0 {
                    bus.effects_ns as f64 / a.blocks as f64 / 1e3
                } else {
                    0.0
                };
                let _ = write!(
                    row.value,
                    "{:.2}% · {:.1} µs/blk (own {:.1} + fx {:.1})",
                    bus.load_pct, bus.us_per_block, own_us, fx_us
                );
            }
            if a.buses.len() > bus_limit {
                let row = self.audio_buses.push_slot();
                let _ = write!(row.label, "+{} more buses", a.buses.len() - bus_limit);
            }

            let fx_limit = LISTED_DETAIL;
            for fx in a.effects.iter().take(fx_limit) {
                let row = self.audio_effects.push_slot();
                let _ = write!(row.label, "{} · {} #{}", fx.bus, fx.kind, fx.index);
                let _ = write!(
                    row.value,
                    "{:.2}% · {:.1} µs/blk",
                    fx.load_pct, fx.us_per_block
                );
            }
            if a.effects.len() > fx_limit {
                let row = self.audio_effects.push_slot();
                let _ = write!(row.label, "+{} more effects", a.effects.len() - fx_limit);
            }
        } else {
            self.audio_header
                .push_str("500 ms interval · audio inactive (no sound playing)");
        }

        // Luau scripts (interval-based, clearly labeled).
        self.scripts_header.clear();
        self.scripts.clear();
        let sframes = f64::from(profile.script_frames);
        if sframes > 0.0 {
            let _ = write!(
                self.scripts_header,
                "{} ms interval · {} frames",
                profile.script_interval_ms, profile.script_frames
            );
            let limit = if profile.tab == 0 {
                LISTED
            } else {
                LISTED_DETAIL
            };
            for s in profile.scripts.iter().take(limit) {
                let row = self.scripts.push_slot();
                row.label.push_str(&s.name);
                let us = s.nanos as f64 / 1e3 / sframes;
                let calls = s.calls as f64 / sframes;
                let bytes = s.bytes as f64;
                if us < 10.0 {
                    let _ = write!(row.value, "{us:.1} µs · ");
                } else {
                    let _ = write!(row.value, "{us:.0} µs · ");
                }
                if (calls - 1.0).abs() < 0.05 {
                    row.value.push_str("1 call · ");
                } else if (calls - calls.round()).abs() < 0.05 {
                    let _ = write!(row.value, "{calls:.0} calls · ");
                } else {
                    let _ = write!(row.value, "{calls:.1} calls · ");
                }
                if bytes < 1024.0 {
                    let _ = write!(row.value, "{bytes:.0} B");
                } else if bytes < 1024.0 * 1024.0 {
                    let _ = write!(row.value, "{:.1} KB", bytes / 1024.0);
                } else {
                    let _ = write!(row.value, "{:.1} MB", bytes / (1024.0 * 1024.0));
                }
            }
            if profile.scripts.len() > limit {
                let row = self.scripts.push_slot();
                let _ = write!(row.label, "+{} more scripts", profile.scripts.len() - limit);
            }
        } else {
            self.scripts_header
                .push_str("500 ms interval · measured while the game plays");
        }
    }
}

/// The profiler's live & historical state.
pub(crate) struct Profile {
    /// Pre-allocated 240-frame ring buffer (`RING_BYTES`).
    ring: Box<[FrameSnapshot; FRAMES]>,
    /// Next write index (`0..FRAMES`).
    head: usize,
    /// Number of valid frames in `ring` (`0..=FRAMES`).
    len: usize,
    /// When `true`, incoming frames do not advance the ring buffer so spikes stay inspectable.
    pub(crate) paused: bool,
    /// Pinned `FrameReport::number` when the user clicked a bar; `None` follows latest.
    pub(crate) selected_frame: Option<u64>,
    /// Active sub-tab (`0..PROFILER_TABS.len()`).
    pub(crate) tab: usize,
    /// Active viewport filter in the GPU sub-tab.
    pub(crate) viewport_filter: ViewportFilter,
    /// Scripts' costs over the last interval, heaviest first.
    pub(crate) scripts: Vec<ScriptProfile>,
    pub(crate) script_frames: u32,
    pub(crate) script_interval_ms: u32,
    counting: u32,
    taken: Option<Instant>,
    /// Audio DSP load over the last interval (reused buffer).
    pub(crate) audio: AudioProfile,
    pub(crate) audio_interval_ms: u32,
    pub(crate) audio_ready: bool,
    audio_taken: Option<Instant>,
    audio_pending: bool,
}

impl Default for Profile {
    fn default() -> Self {
        Self {
            ring: vec![FrameSnapshot::default(); FRAMES]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| unreachable!("len == FRAMES")),
            head: 0,
            len: 0,
            paused: false,
            selected_frame: None,
            tab: 0,
            viewport_filter: ViewportFilter::All,
            scripts: Vec::new(),
            script_frames: 0,
            script_interval_ms: INTERVAL.as_millis() as u32,
            counting: 0,
            taken: None,
            audio: AudioProfile::default(),
            audio_interval_ms: INTERVAL.as_millis() as u32,
            audio_ready: false,
            audio_taken: None,
            audio_pending: false,
        }
    }
}

impl Profile {
    /// Records one completed CPU frame plus any GPU timestamps read back this frame from
    /// `graph`. GPU times are attached to their original `FrameReport::number` via
    /// `RenderGraph::gpu_times_frame()` so readback latency never shifts the graph.
    pub(crate) fn note_graph(
        &mut self,
        report: &FrameReport,
        graph: &RenderGraph,
        physics3d: Option<PhysicsStats>,
        physics2d: Option<Physics2dStats>,
    ) {
        self.note_raw(
            report,
            graph.gpu_pass_times(),
            graph.gpu_frame_time(),
            graph.gpu_times_frame(),
            |id| graph.gpu_scope_label(id),
            physics3d,
            physics2d,
        );
    }

    /// Lower-level recording entry point (also used directly in unit tests without a GPU).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn note_raw<'a, F>(
        &mut self,
        report: &FrameReport,
        passes: &[PassTime],
        gpu_us: Option<f32>,
        gpu_frame: Option<u64>,
        scope_label: F,
        physics3d: Option<PhysicsStats>,
        physics2d: Option<Physics2dStats>,
    ) where
        F: FnMut(u32) -> Option<&'a str>,
    {
        if self.paused {
            return;
        }
        let mut snap = FrameSnapshot {
            frame_number: report.number,
            cpu_ms: (report.cpu / 1e3) as f32,
            ticks: report.ticks,
            physics3d_us: report.physics3d as f32,
            physics2d_us: report.physics2d as f32,
            physics3d,
            physics2d,
            ..FrameSnapshot::default()
        };
        let stages = [
            ("wait for GPU", report.wait as f32),
            ("acquire", report.acquire as f32),
            ("simulate", report.simulate as f32),
            ("propagate", report.propagate as f32),
            ("extract", report.extract as f32),
            ("present hook", report.interpolate as f32),
            ("animate", report.animate as f32),
            ("probes", report.probes as f32),
            ("sound", report.sound as f32),
            ("streaming", report.streaming as f32),
            ("pools", report.pools as f32),
            ("upload", report.upload as f32),
            ("compose", report.compose as f32),
            ("record", report.execute as f32),
            ("submit", report.submit as f32),
            ("present", report.present as f32),
        ];
        snap.stages = stages;
        snap.stages_len = stages.len() as u8;
        snap.stages
            .sort_unstable_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(core::cmp::Ordering::Equal));

        let slot = self.head;
        self.ring[slot] = snap;
        self.head = (self.head + 1) % FRAMES;
        if self.len < FRAMES {
            self.len += 1;
        }

        // Attach GPU timestamps to the exact original frame they were recorded in.
        if gpu_us.is_some() || !passes.is_empty() {
            let target_slot = match gpu_frame {
                Some(num) => self.find_slot_by_frame(num),
                None => Some(slot),
            };
            if let Some(idx) = target_slot {
                self.ring[idx].attach_gpu_sorted(passes, gpu_us, scope_label);
            }
        }
    }

    /// Toggles pause; resuming returns inspection to the live latest frame.
    pub(crate) fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        if !self.paused {
            self.selected_frame = None;
        }
    }

    /// Selects the `bar_index`-th bar (oldest first, `0..len`) and pauses so the frame stays
    /// pinned for inspection.
    pub(crate) fn select_bar(&mut self, bar_index: usize) {
        if bar_index < self.len {
            self.selected_frame = Some(self.at(bar_index).frame_number);
            self.paused = true;
        }
    }

    /// Number of valid frames currently stored (`0..=FRAMES`).
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// The `i`-th frame in chronological order (`0` = oldest, `len - 1` = latest).
    pub(crate) fn at(&self, i: usize) -> &FrameSnapshot {
        debug_assert!(i < self.len);
        let oldest = (self.head + FRAMES - self.len) % FRAMES;
        &self.ring[(oldest + i) % FRAMES]
    }

    fn find_slot_by_frame(&self, frame_number: u64) -> Option<usize> {
        let oldest = (self.head + FRAMES - self.len) % FRAMES;
        // Scan newest-first: GPU readback is typically 2-3 frames behind head.
        for offset in (0..self.len).rev() {
            let idx = (oldest + offset) % FRAMES;
            if self.ring[idx].frame_number == frame_number {
                return Some(idx);
            }
        }
        None
    }

    /// The latest recorded frame.
    pub(crate) fn latest(&self) -> Option<&FrameSnapshot> {
        (self.len > 0).then(|| self.at(self.len - 1))
    }

    /// The latest recorded frame that has received GPU timestamps.
    pub(crate) fn latest_with_gpu(&self) -> Option<&FrameSnapshot> {
        for i in (0..self.len).rev() {
            let snap = self.at(i);
            if snap.has_gpu {
                return Some(snap);
            }
        }
        None
    }

    /// The frame currently being inspected: pinned selection if valid, otherwise latest.
    pub(crate) fn inspected(&self) -> Option<&FrameSnapshot> {
        if let Some(num) = self.selected_frame
            && let Some(idx) = self.find_slot_by_frame(num)
        {
            return Some(&self.ring[idx]);
        }
        self.latest()
    }

    /// Longest CPU or GPU time among the frames kept, at least a 60 Hz frame (16.67 ms).
    pub(crate) fn scale(&self) -> f32 {
        let mut max_ms = BUDGET_60_MS;
        for i in 0..self.len {
            let snap = self.at(i);
            max_ms = max_ms.max(snap.cpu_ms).max(snap.gpu_ms.unwrap_or(0.0));
        }
        max_ms
    }

    /// The game's scripts after a frame, timed while `watched` (the panel open while the
    /// game plays; ADR 0114 §11): their costs taken every 500 ms, over the frames since.
    pub(crate) fn watch_scripts(
        &mut self,
        mut scripts: Option<&mut Scripts>,
        watched: bool,
        now: Instant,
    ) {
        if let Some(scripts) = scripts.as_deref_mut() {
            scripts.set_profiling(watched);
        }
        let (Some(scripts), true) = (scripts, watched) else {
            if !self.paused {
                self.scripts.clear();
                self.script_frames = 0;
                self.taken = None;
            }
            return;
        };
        self.counting += 1;
        match self.taken {
            Some(t) if now.duration_since(t) < INTERVAL => {}
            taken => {
                scripts.take_profile(&mut self.scripts);
                self.scripts.sort_unstable_by(|a, b| b.nanos.cmp(&a.nanos));
                let frames = core::mem::take(&mut self.counting);
                self.script_frames = if taken.is_some() { frames } else { 0 };
                if let Some(prev) = taken {
                    self.script_interval_ms = now.duration_since(prev).as_millis().max(1) as u32;
                }
                self.taken = Some(now);
            }
        }
    }

    /// Opt-in audio DSP profiling while `watched` (Profiler open and not paused): enables
    /// audio-thread timing and takes a consistent interval every 500 ms with zero
    /// steady-state allocations.
    pub(crate) fn watch_audio(&mut self, player: &mut Player, watched: bool, now: Instant) {
        player.set_audio_profiling(watched);
        if !watched {
            if !self.paused {
                self.audio_taken = None;
                self.audio_pending = false;
            }
            return;
        }
        let due = self.audio_pending
            || self
                .audio_taken
                .is_none_or(|t| now.duration_since(t) >= INTERVAL);
        if !due {
            return;
        }
        if player.take_audio_profile(&mut self.audio) {
            if let Some(prev) = self.audio_taken {
                self.audio_interval_ms = now.duration_since(prev).as_millis().max(1) as u32;
                self.audio_ready = true;
            }
            self.audio_taken = Some(now);
            self.audio_pending = false;
        } else {
            self.audio_pending = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_render::graph::SYSTEM_SCOPE_BIT;

    fn pass(name: &'static str, scope: Option<u32>, queue: QueueKind, gpu_us: f32) -> PassTime {
        PassTime {
            name,
            scope,
            queue,
            gpu_us,
            span_us: gpu_us,
        }
    }

    #[test]
    fn ring_buffer_holds_240_frames_and_binds_gpu_readback_to_exact_frame_number() {
        let mut profile = Profile::default();
        const {
            assert!(
                RING_BYTES < 512 * 1024,
                "240-frame ring buffer footprint unexpectedly large"
            );
        }
        const MAIN: u32 = SYSTEM_SCOPE_BIT | 1;
        const UI: u32 = SYSTEM_SCOPE_BIT | 4;

        // Push 245 frames with 2-frame delayed GPU readback.
        for n in 1u64..=245 {
            let report = FrameReport {
                number: n,
                cpu: 2000.0 + n as f64,
                simulate: 400.0,
                physics3d: 120.0,
                physics2d: 80.0,
                ticks: 2,
                compose: 300.0,
                execute: 900.0,
                ..FrameReport::default()
            };
            let (passes, gpu_us, gpu_frame) = if n >= 3 {
                let completed = n - 2;
                (
                    vec![
                        pass("shadow", Some(MAIN), QueueKind::Graphics, 1500.0),
                        pass("bloom", Some(MAIN), QueueKind::AsyncCompute, 300.0),
                        pass("bloom", Some(MAIN), QueueKind::AsyncCompute, 200.0),
                        pass("ui", Some(UI), QueueKind::Graphics, 250.0),
                    ],
                    Some(2000.0 + completed as f32),
                    Some(completed),
                )
            } else {
                (Vec::new(), None, None)
            };
            let label = |id: u32| match id {
                MAIN => Some("Main Viewport"),
                UI => Some("UI & Overlay"),
                _ => None,
            };
            profile.note_raw(&report, &passes, gpu_us, gpu_frame, label, None, None);
        }

        assert_eq!(profile.len(), FRAMES);
        // Oldest is frame 6, newest is frame 245.
        assert_eq!(profile.at(0).frame_number, 6);
        assert_eq!(profile.latest().unwrap().frame_number, 245);
        // Frames 244 and 245 have not received GPU readback yet -> gpu_ms == None.
        assert_eq!(profile.latest().unwrap().gpu_ms, None);
        // Frame 243 received its exact GPU time (2000 + 243 = 2243 µs = 2.243 ms), NOT shifted to 245!
        let f243 = profile.latest_with_gpu().unwrap();
        assert_eq!(f243.frame_number, 243);
        assert!((f243.gpu_ms.unwrap() - 2.243).abs() < 1e-4);
        assert!(f243.gpu_async_overlap);
        assert_eq!(f243.scopes().len(), 2);
        assert_eq!(f243.scopes()[0].label(), "Main Viewport");
        assert_eq!(f243.scopes()[1].label(), "UI & Overlay");
        // Verify bloom aggregated with count 2 and async flag preserved.
        let bloom = f243.passes().iter().find(|p| p.name == "bloom").unwrap();
        assert_eq!(bloom.count, 2);
        assert!((bloom.gpu_us - 500.0).abs() < 1e-3);
        assert!(bloom.async_compute);
        assert_eq!(
            f243.scopes()[usize::from(bloom.scope_idx)].label(),
            "Main Viewport"
        );
    }

    #[test]
    fn pause_and_frame_selection_freeze_history_and_pin_inspected_frame() {
        let mut profile = Profile::default();
        for n in 1u64..=10 {
            let report = FrameReport {
                number: n,
                cpu: if n == 5 { 25_000.0 } else { 2_000.0 },
                ..FrameReport::default()
            };
            profile.note_raw(&report, &[], Some(1_000.0), Some(n), |_| None, None, None);
        }
        // Select the spike at bar index 4 (frame #5).
        profile.select_bar(4);
        assert!(profile.paused);
        assert_eq!(profile.inspected().unwrap().frame_number, 5);
        assert!((profile.inspected().unwrap().cpu_ms - 25.0).abs() < 1e-3);

        // New frames while paused do not overwrite or shift the ring buffer.
        let report = FrameReport {
            number: 11,
            cpu: 1_000.0,
            ..FrameReport::default()
        };
        profile.note_raw(&report, &[], Some(1_000.0), Some(11), |_| None, None, None);
        assert_eq!(profile.len(), 10);
        assert_eq!(profile.inspected().unwrap().frame_number, 5);

        // Resume returns to live mode.
        profile.toggle_pause();
        assert!(!profile.paused);
        assert_eq!(profile.selected_frame, None);
        assert_eq!(profile.inspected().unwrap().frame_number, 10);
    }

    #[test]
    fn overflow_counts_omitted_scopes_and_passes() {
        let mut profile = Profile::default();
        let report = FrameReport {
            number: 1,
            cpu: 3_000.0,
            ..FrameReport::default()
        };
        let mut passes = Vec::new();
        // 10 distinct scopes (> MAX_SCOPES = 8)
        for s in 0..10u32 {
            passes.push(pass("p", Some(s), QueueKind::Graphics, 100.0));
        }
        // Plus 30 distinct pass names in scope 0 (> MAX_PASSES = 24)
        let names: [&'static str; 30] = [
            "p00", "p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08", "p09", "p10", "p11",
            "p12", "p13", "p14", "p15", "p16", "p17", "p18", "p19", "p20", "p21", "p22", "p23",
            "p24", "p25", "p26", "p27", "p28", "p29",
        ];
        for &name in &names {
            passes.push(pass(name, Some(0), QueueKind::Graphics, 10.0));
        }
        profile.note_raw(
            &report,
            &passes,
            Some(1_300.0),
            Some(1),
            |_| Some("VP"),
            None,
            None,
        );
        let snap = profile.latest().unwrap();
        assert_eq!(snap.scopes().len(), MAX_SCOPES);
        assert_eq!(snap.scopes_omitted, 2);
        assert_eq!(snap.passes().len(), MAX_PASSES);
        assert!(snap.passes_omitted > 0);

        let mut text = ProfilerText::default();
        profile.tab = 1;
        text.populate(&profile);
        assert!(
            text.viewports
                .as_slice()
                .iter()
                .any(|r| r.label.contains("+2 omitted"))
        );
        assert!(
            text.passes
                .as_slice()
                .iter()
                .any(|r| r.label.contains("more passes"))
        );
    }
}
