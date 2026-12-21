//! Bounded, deterministic FIFO asynchronous pathfinding queue (MT-5).
//!
//! Requests submitted during tick `N` are processed starting on tick `N + 1` before script
//! `on_tick` hooks run. Each [`NavPathQueue::step_tick`] pops a fixed FIFO budget
//! (`batch_per_tick`), evaluates the selected batch in parallel on the engine's
//! [`ThreadPool`] via a bounded [`NavQueryPool`], waits for the selected batch to finish,
//! and publishes results in exact FIFO order on the game thread. This guarantees a
//! reproducible delivery tick regardless of worker scheduling speed.
//!
//! Results are consumed once by [`NavPathQueue::poll`]. Unpolled terminal entries expire
//! after [`NavPathQueueConfig::result_ttl_ticks`] ticks (cf. DetourCrowd's `keepAlive` aging)
//! so abandoned tickets cannot leak slots or memory.

use crate::{
    NavError, NavMesh, NavQueryPool, PathBatchOut, PathRequest, PathStatus, SharedNavMesh,
};
use core::mem::size_of_val;
use core::sync::atomic::{AtomicU64, Ordering};
use engine_core::jobs::ThreadPool;
use engine_core::math::Vec3;
use std::collections::VecDeque;

static NEXT_QUEUE_ID: AtomicU64 = AtomicU64::new(1);

/// Configuration bounds for [`NavPathQueue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NavPathQueueConfig {
    /// Maximum number of active tracked tickets (pending + unpolled terminal results).
    /// Default: `1024`.
    pub max_requests: usize,
    /// Fixed FIFO number of pending requests evaluated per [`NavPathQueue::step_tick`].
    /// Default: `64`.
    pub batch_per_tick: usize,
    /// Backpressure threshold for live corner bytes in unpolled results. Checked before
    /// admitting a request or starting a batch. One batch can cross it. Default: `2 MiB`.
    pub max_result_bytes: usize,
    /// Number of ticks a terminal result (`Complete`, `Partial`, `None`, `Stale`,
    /// `Cancelled`) is kept before automatic eviction. Default: `120` (2 s at 60 Hz).
    pub result_ttl_ticks: u32,
}

impl Default for NavPathQueueConfig {
    fn default() -> Self {
        Self {
            max_requests: 1024,
            batch_per_tick: 64,
            max_result_bytes: 2 * 1024 * 1024,
            result_ttl_ticks: 120,
        }
    }
}

/// Opaque generational handle returned by [`NavPathQueue::submit`].
///
/// Bound to a specific queue instance, slot generation, and mesh generation so an expired,
/// cancelled, stale, or previously consumed ticket can never observe a newer request's result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PathTicket {
    queue_id: u64,
    slot: u32,
    slot_gen: u64,
    mesh_gen: u64,
}

/// Reason [`NavPathQueue::submit`] rejected a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmitError {
    /// No navigation mesh is currently installed.
    NoMesh,
    /// `from`, `to`, or `extent` contains a non-finite coordinate.
    InvalidCoords,
    /// Request slot limit or result memory limit reached.
    QueueFull,
}

/// Outcome of polling a [`PathTicket`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollResult {
    /// Request is still queued for a future tick.
    Pending,
    /// Complete path delivered (corners copied into caller buffer; ticket now consumed).
    Complete,
    /// Partial path delivered (corners copied into caller buffer; ticket now consumed).
    Partial,
    /// Search finished with no path (ticket now consumed).
    None,
    /// Navigation mesh was replaced or cleared after submission (ticket now consumed).
    Stale,
    /// Request was cancelled via [`NavPathQueue::cancel`] (ticket now consumed).
    Cancelled,
    /// Unknown ticket, already consumed, expired after TTL, or from a reset/destroyed queue.
    Invalid,
}

#[derive(Debug)]
enum SlotState {
    Free,
    Pending {
        request: PathRequest,
        submitted_tick: u64,
    },
    Ready {
        status: PathStatus,
        ttl: u32,
    },
    Stale {
        ttl: u32,
    },
    Cancelled {
        ttl: u32,
    },
}

#[derive(Debug)]
struct Slot {
    slot_gen: u64,
    mesh_gen: u64,
    state: SlotState,
    /// Reusable corner storage for `Ready` state (kept allocated across reuses for zero
    /// steady-state allocations; cleared when the slot leaves `Ready`).
    corners: Vec<Vec3>,
}

impl Slot {
    fn new() -> Self {
        Self {
            slot_gen: 1,
            mesh_gen: 0,
            state: SlotState::Free,
            corners: Vec::new(),
        }
    }
}

/// Bounded asynchronous navigation pathfinding queue with deterministic per-tick FIFO
/// batch evaluation on a [`ThreadPool`] (MT-5).
pub struct NavPathQueue {
    queue_id: u64,
    config: NavPathQueueConfig,
    mesh_gen: u64,
    current_tick: u64,
    current_mesh: Option<SharedNavMesh>,
    pool: Option<NavQueryPool>,
    slots: Vec<Slot>,
    free_slots: Vec<u32>,
    pending_fifo: VecDeque<(u32, u64)>,
    pending_count: usize,
    used_result_bytes: usize,
    /// Reusable scratch buffers for `step_tick` (zero steady-state allocations).
    batch_slots: Vec<(u32, u64)>,
    batch_requests: Vec<PathRequest>,
    batch_out: PathBatchOut,
}

impl core::fmt::Debug for NavPathQueue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NavPathQueue")
            .field("mesh_gen", &self.mesh_gen)
            .field("current_tick", &self.current_tick)
            .field("pending", &self.pending_count)
            .field("used_result_bytes", &self.used_result_bytes)
            .finish()
    }
}

impl Default for NavPathQueue {
    fn default() -> Self {
        Self::new(NavPathQueueConfig::default())
    }
}

impl NavPathQueue {
    /// Creates an empty queue with the given bounds.
    #[must_use]
    pub fn new(config: NavPathQueueConfig) -> Self {
        let max_requests = config.max_requests.max(1);
        let batch_per_tick = config.batch_per_tick.max(1);
        let config = NavPathQueueConfig {
            max_requests,
            batch_per_tick,
            result_ttl_ticks: config.result_ttl_ticks.max(1),
            ..config
        };
        let mut slots = Vec::with_capacity(max_requests);
        let mut free_slots = Vec::with_capacity(max_requests);
        for i in 0..max_requests {
            slots.push(Slot::new());
            free_slots.push((max_requests - 1 - i) as u32);
        }
        Self {
            queue_id: NEXT_QUEUE_ID.fetch_add(1, Ordering::Relaxed),
            config,
            mesh_gen: 1,
            current_tick: 0,
            current_mesh: None,
            pool: None,
            slots,
            free_slots,
            pending_fifo: VecDeque::with_capacity(max_requests),
            pending_count: 0,
            used_result_bytes: 0,
            batch_slots: Vec::with_capacity(batch_per_tick),
            batch_requests: Vec::with_capacity(batch_per_tick),
            batch_out: PathBatchOut::new(),
        }
    }

    /// Queue configuration bounds.
    #[must_use]
    pub fn config(&self) -> NavPathQueueConfig {
        self.config
    }

    /// Current navigation mesh generation.
    #[must_use]
    pub fn mesh_generation(&self) -> u64 {
        self.mesh_gen
    }

    /// Number of currently queued (unprocessed) requests.
    #[must_use]
    pub fn pending_len(&self) -> usize {
        self.pending_count
    }

    /// Number of active slots (pending + unpolled terminal results).
    #[must_use]
    pub fn active_slots(&self) -> usize {
        self.slots.len() - self.free_slots.len()
    }

    /// Stored corner bytes currently held across all unpolled ready results.
    #[must_use]
    pub fn used_result_bytes(&self) -> usize {
        self.used_result_bytes
    }

    /// The shared [`NavQueryPool`] for the currently active mesh, if any.
    #[must_use]
    pub fn query_pool(&self) -> Option<&NavQueryPool> {
        self.pool.as_ref()
    }

    /// Evaluates a synchronous batch of path requests using this queue's cached bounded
    /// [`NavQueryPool`] on `jobs` (or inline when `jobs` is `None`), preserving input order
    /// in `out`. Returns `false` (leaving `out` empty) if no navigation mesh is installed.
    pub fn find_paths_batch(
        &self,
        jobs: Option<&ThreadPool>,
        requests: &[PathRequest],
        out: &mut PathBatchOut,
    ) -> bool {
        let Some(pool) = &self.pool else {
            out.clear();
            return false;
        };
        if let Some(jobs) = jobs {
            pool.find_paths_batch(jobs, requests, out);
        } else {
            pool.find_paths_batch_inline(requests, out);
        }
        true
    }

    /// Returns `true` if `sync_mesh` / `set_shared_mesh` is needed for a world whose active
    /// [`NavMesh`] has identifier `mesh_id` (or `None` if absent) and optional `jobs` pool.
    ///
    /// Allows callers holding a `World` to skip cloning [`SharedNavMesh`] on steady-state
    /// ticks when neither the mesh nor the worker pool capacity changed.
    #[must_use]
    pub fn needs_sync(&self, mesh_id: Option<u64>, jobs: Option<&ThreadPool>) -> bool {
        let cur_id = self.current_mesh.as_ref().map(SharedNavMesh::id);
        if cur_id != mesh_id {
            return true;
        }
        if let (Some(_), Some(jobs)) = (&self.current_mesh, jobs) {
            let want = (jobs.num_workers() + 1).clamp(1, NavQueryPool::DEFAULT_MAX_CONTEXTS);
            return self.pool.as_ref().is_none_or(|p| p.capacity() < want);
        }
        false
    }

    /// Synchronizes the queue with the world's current [`NavMesh`].
    ///
    /// If the mesh pointer changed (scene switch, rebake, or removal), increments
    /// `mesh_generation`, rebuilds the bounded [`NavQueryPool`] (sized to `jobs` up to 8
    /// contexts, or 1 without `jobs`), and marks all existing pending/ready tickets as
    /// [`PollResult::Stale`] while immediately freeing stored corner bytes.
    pub fn sync_mesh(
        &mut self,
        mesh: Option<&NavMesh>,
        jobs: Option<&ThreadPool>,
    ) -> Result<bool, NavError> {
        let same = match (&self.current_mesh, mesh) {
            (None, None) => true,
            (Some(cur), Some(next)) => cur.ptr_eq(next.shared_ref()),
            _ => false,
        };
        if same {
            // If a pool was initially built with 1 context (no `jobs` yet) and `jobs` is now
            // available, upgrade the pool capacity transparently without invalidating tickets.
            if let (Some(shared), Some(jobs)) = (&self.current_mesh, jobs) {
                let want = (jobs.num_workers() + 1).clamp(1, NavQueryPool::DEFAULT_MAX_CONTEXTS);
                if self.pool.as_ref().is_none_or(|p| p.capacity() < want) {
                    self.pool = Some(NavQueryPool::for_pool(shared.clone(), jobs)?);
                }
            }
            return Ok(false);
        }
        self.set_shared_mesh(mesh.map(NavMesh::share), jobs)?;
        Ok(true)
    }

    /// Synchronizes the queue with an optional [`SharedNavMesh`] and worker pool.
    ///
    /// Unlike [`Self::set_shared_mesh`], if `mesh` has the same [`SharedNavMesh::id`] as the
    /// active mesh, existing tickets are preserved and only the internal [`NavQueryPool`]
    /// capacity is upgraded when `jobs` provides more concurrency.
    pub fn sync_shared_mesh(
        &mut self,
        mesh: Option<SharedNavMesh>,
        jobs: Option<&ThreadPool>,
    ) -> Result<bool, NavError> {
        let same = match (&self.current_mesh, &mesh) {
            (None, None) => true,
            (Some(cur), Some(next)) => cur.id() == next.id(),
            _ => false,
        };
        if same {
            if let (Some(shared), Some(jobs)) = (&self.current_mesh, jobs) {
                let want = (jobs.num_workers() + 1).clamp(1, NavQueryPool::DEFAULT_MAX_CONTEXTS);
                if self.pool.as_ref().is_none_or(|p| p.capacity() < want) {
                    self.pool = Some(NavQueryPool::for_pool(shared.clone(), jobs)?);
                }
            }
            return Ok(false);
        }
        self.set_shared_mesh(mesh, jobs)?;
        Ok(true)
    }

    /// Explicitly sets or clears the active [`SharedNavMesh`], marking existing non-cancelled
    /// tickets as [`PollResult::Stale`].
    pub fn set_shared_mesh(
        &mut self,
        mesh: Option<SharedNavMesh>,
        jobs: Option<&ThreadPool>,
    ) -> Result<(), NavError> {
        self.mesh_gen = self.mesh_gen.wrapping_add(1).max(1);
        self.pending_fifo.clear();
        self.pending_count = 0;
        let ttl = self.config.result_ttl_ticks;
        for slot in &mut self.slots {
            match slot.state {
                SlotState::Pending { .. } => {
                    slot.state = SlotState::Stale { ttl };
                }
                SlotState::Ready { .. } => {
                    let bytes = size_of_val(slot.corners.as_slice());
                    self.used_result_bytes = self.used_result_bytes.saturating_sub(bytes);
                    slot.corners.clear();
                    slot.state = SlotState::Stale { ttl };
                }
                SlotState::Free | SlotState::Stale { .. } | SlotState::Cancelled { .. } => {}
            }
        }
        // A failed Detour allocation must not leave the previous scene queryable.
        self.current_mesh = None;
        self.pool = None;
        self.pool = match &mesh {
            Some(shared) => Some(match jobs {
                Some(j) => NavQueryPool::for_pool(shared.clone(), j)?,
                None => NavQueryPool::new(shared.clone(), 1)?,
            }),
            None => None,
        };
        self.current_mesh = mesh;
        Ok(())
    }

    /// Resets all queued and ready state (e.g. on save-game load or Play/Stop world restore)
    /// so every previously issued [`PathTicket`] returns [`PollResult::Invalid`] and can
    /// never receive a new request's result.
    pub fn reset_for_world_restore(&mut self) {
        self.mesh_gen = self.mesh_gen.wrapping_add(1).max(1);
        self.pending_fifo.clear();
        self.pending_count = 0;
        self.used_result_bytes = 0;
        self.free_slots.clear();
        for (i, slot) in self.slots.iter_mut().enumerate().rev() {
            slot.slot_gen = slot.slot_gen.wrapping_add(1).max(1);
            slot.mesh_gen = 0;
            slot.corners.clear();
            slot.state = SlotState::Free;
            self.free_slots.push(i as u32);
        }
    }

    /// Submits a path request to be evaluated starting on the next [`Self::step_tick`].
    pub fn submit(&mut self, request: PathRequest) -> Result<PathTicket, SubmitError> {
        if !request.from.is_finite() || !request.to.is_finite() || !request.extent.is_finite() {
            return Err(SubmitError::InvalidCoords);
        }
        if self.current_mesh.is_none() {
            return Err(SubmitError::NoMesh);
        }
        if self.used_result_bytes >= self.config.max_result_bytes {
            return Err(SubmitError::QueueFull);
        }
        // A cancelled ticket may have been polled and its slot reused before the next
        // tick. Compact only when full, preserving FIFO among live requests. A pending
        // request always owns a slot, so a free slot guarantees room after compaction.
        if self.pending_fifo.len() == self.slots.len() && !self.free_slots.is_empty() {
            self.pending_fifo.retain(|&(idx, generation)| {
                let slot = &self.slots[idx as usize];
                slot.slot_gen == generation && matches!(slot.state, SlotState::Pending { .. })
            });
        }
        let Some(slot_idx) = self.free_slots.pop() else {
            return Err(SubmitError::QueueFull);
        };
        let slot = &mut self.slots[slot_idx as usize];
        let slot_gen = slot.slot_gen;
        let mesh_gen = self.mesh_gen;
        slot.mesh_gen = mesh_gen;
        slot.corners.clear();
        slot.state = SlotState::Pending {
            request,
            submitted_tick: self.current_tick,
        };
        self.pending_fifo.push_back((slot_idx, slot_gen));
        self.pending_count += 1;
        Ok(PathTicket {
            queue_id: self.queue_id,
            slot: slot_idx,
            slot_gen,
            mesh_gen,
        })
    }

    /// Cancels an active pending or unpolled ready ticket.
    ///
    /// Returns `true` if the ticket was cancelled; a subsequent [`Self::poll`] will report
    /// [`PollResult::Cancelled`] once and then release the slot.
    pub fn cancel(&mut self, ticket: PathTicket) -> bool {
        if ticket.queue_id != self.queue_id {
            return false;
        }
        let Some(slot) = self.slots.get_mut(ticket.slot as usize) else {
            return false;
        };
        if slot.slot_gen != ticket.slot_gen {
            return false;
        }
        match slot.state {
            SlotState::Pending { .. } => {
                self.pending_count = self.pending_count.saturating_sub(1);
                slot.state = SlotState::Cancelled {
                    ttl: self.config.result_ttl_ticks,
                };
                true
            }
            SlotState::Ready { .. } => {
                let bytes = size_of_val(slot.corners.as_slice());
                self.used_result_bytes = self.used_result_bytes.saturating_sub(bytes);
                slot.corners.clear();
                slot.state = SlotState::Cancelled {
                    ttl: self.config.result_ttl_ticks,
                };
                true
            }
            SlotState::Free | SlotState::Stale { .. } | SlotState::Cancelled { .. } => false,
        }
    }

    /// Polls `ticket`. When ready (`Complete` or `Partial`), copies corners into `out`
    /// (cleared first) and consumes the ticket so subsequent polls return
    /// [`PollResult::Invalid`].
    pub fn poll(&mut self, ticket: PathTicket, out: &mut Vec<Vec3>) -> PollResult {
        out.clear();
        if ticket.queue_id != self.queue_id {
            return PollResult::Invalid;
        }
        let idx = ticket.slot as usize;
        if idx >= self.slots.len() || self.slots[idx].slot_gen != ticket.slot_gen {
            return PollResult::Invalid;
        }
        match self.slots[idx].state {
            SlotState::Free => PollResult::Invalid,
            SlotState::Pending { .. } => {
                if ticket.mesh_gen != self.mesh_gen {
                    self.pending_count = self.pending_count.saturating_sub(1);
                    self.release_slot(idx);
                    PollResult::Stale
                } else {
                    PollResult::Pending
                }
            }
            SlotState::Ready { status, .. } => {
                if ticket.mesh_gen != self.mesh_gen {
                    self.release_slot(idx);
                    return PollResult::Stale;
                }
                out.extend_from_slice(&self.slots[idx].corners);
                self.release_slot(idx);
                match status {
                    PathStatus::Complete => PollResult::Complete,
                    PathStatus::Partial => PollResult::Partial,
                    PathStatus::None => PollResult::None,
                }
            }
            SlotState::Stale { .. } => {
                self.release_slot(idx);
                PollResult::Stale
            }
            SlotState::Cancelled { .. } => {
                self.release_slot(idx);
                PollResult::Cancelled
            }
        }
    }

    /// Advances the queue by one simulation tick (call once per tick **before** `on_tick`):
    ///
    /// 1. Ages unpolled terminal entries and reclaims expired slots (`ttl == 0`).
    /// 2. Pops up to `batch_per_tick` non-cancelled requests submitted on earlier ticks in
    ///    strict FIFO order.
    /// 3. Evaluates that fixed batch to completion on `jobs` via [`NavQueryPool::find_paths_batch`]
    ///    (or inline on a single context if `jobs` is `None`).
    /// 4. Publishes results in exact FIFO order on the game thread.
    ///
    /// Returns the number of requests evaluated in this tick.
    pub fn step_tick(&mut self, jobs: Option<&ThreadPool>) -> usize {
        engine_profiler::zone!("nav::queue::step_tick");
        self.current_tick += 1;
        let now_tick = self.current_tick;

        if self.active_slots() == 0 {
            // All remaining FIFO entries are tombstones from consumed cancellations.
            self.pending_fifo.clear();
            return 0;
        }

        // 1. Age and evict expired terminal slots.
        for i in 0..self.slots.len() {
            let expired = match &mut self.slots[i].state {
                SlotState::Ready { ttl, .. }
                | SlotState::Stale { ttl }
                | SlotState::Cancelled { ttl } => {
                    *ttl = ttl.saturating_sub(1);
                    *ttl == 0
                }
                SlotState::Free | SlotState::Pending { .. } => false,
            };
            if expired {
                self.release_slot(i);
            }
        }

        // 2. Pop up to `batch_per_tick` live pending requests submitted in earlier ticks
        //    (pausing if stored ready results have reached `max_result_bytes`).
        if self.used_result_bytes >= self.config.max_result_bytes {
            return 0;
        }
        self.batch_slots.clear();
        self.batch_requests.clear();
        while self.batch_requests.len() < self.config.batch_per_tick {
            let Some(&(slot_idx, slot_gen)) = self.pending_fifo.front() else {
                break;
            };
            let slot = &self.slots[slot_idx as usize];
            if slot.slot_gen != slot_gen {
                self.pending_fifo.pop_front();
                continue;
            }
            match slot.state {
                SlotState::Pending {
                    request,
                    submitted_tick,
                } => {
                    if submitted_tick >= now_tick {
                        // Submitted during this tick; leave for the next tick.
                        break;
                    }
                    self.pending_fifo.pop_front();
                    self.pending_count = self.pending_count.saturating_sub(1);
                    self.batch_slots.push((slot_idx, slot_gen));
                    self.batch_requests.push(request);
                }
                _ => {
                    // Cancelled or stale while sitting in FIFO.
                    self.pending_fifo.pop_front();
                }
            }
        }

        let count = self.batch_requests.len();
        if count == 0 {
            return 0;
        }

        // 3. Evaluate the selected batch to completion on `jobs`.
        let Some(pool) = &self.pool else {
            let ttl = self.config.result_ttl_ticks;
            for &(slot_idx, slot_gen) in &self.batch_slots {
                let slot = &mut self.slots[slot_idx as usize];
                if slot.slot_gen == slot_gen && matches!(slot.state, SlotState::Pending { .. }) {
                    slot.state = SlotState::Stale { ttl };
                }
            }
            return 0;
        };

        if let Some(jobs) = jobs {
            pool.find_paths_batch(jobs, &self.batch_requests, &mut self.batch_out);
        } else {
            // Single-threaded fallback when called outside a `ThreadPool` (e.g. unit tests).
            pool.find_paths_batch_inline(&self.batch_requests, &mut self.batch_out);
        }

        // 4. Publish results on the game thread in exact FIFO order.
        let ttl = self.config.result_ttl_ticks;
        for (i, &(slot_idx, slot_gen)) in self.batch_slots.iter().enumerate() {
            let slot = &mut self.slots[slot_idx as usize];
            if slot.slot_gen != slot_gen || !matches!(slot.state, SlotState::Pending { .. }) {
                continue;
            }
            let status = self.batch_out.status(i);
            let corners = self.batch_out.corners(i);
            let bytes = size_of_val(corners);
            slot.corners.clear();
            if status != PathStatus::None {
                slot.corners.extend_from_slice(corners);
                self.used_result_bytes += bytes;
            }
            slot.state = SlotState::Ready { status, ttl };
        }
        count
    }

    fn release_slot(&mut self, idx: usize) {
        let slot = &mut self.slots[idx];
        if matches!(slot.state, SlotState::Ready { .. }) {
            let bytes = size_of_val(slot.corners.as_slice());
            self.used_result_bytes = self.used_result_bytes.saturating_sub(bytes);
        }
        slot.corners.clear();
        slot.state = SlotState::Free;
        slot.slot_gen = slot.slot_gen.wrapping_add(1).max(1);
        slot.mesh_gen = 0;
        self.free_slots.push(idx as u32);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BakeSettings, bake};

    fn test_mesh() -> NavMesh {
        let vertices = [
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 4.0),
            Vec3::new(12.0, 0.0, 4.0),
            Vec3::new(12.0, 0.0, 0.0),
            Vec3::new(8.0, 0.0, 4.0),
            Vec3::new(8.0, 0.0, 12.0),
            Vec3::new(12.0, 0.0, 12.0),
            Vec3::new(0.0, 0.0, 8.0),
            Vec3::new(0.0, 0.0, 12.0),
        ];
        let triangles = [
            [0, 1, 2],
            [0, 2, 3],
            [4, 5, 6],
            [4, 6, 2],
            [7, 8, 5],
            [7, 5, 4],
        ];
        let data = bake(
            &vertices,
            &triangles,
            &BakeSettings {
                tile_cells: 24,
                ..BakeSettings::default()
            },
            None,
        )
        .unwrap();
        NavMesh::new(&data).unwrap()
    }

    fn req_a() -> PathRequest {
        PathRequest::new(Vec3::new(1.5, 0.0, 2.0), Vec3::new(1.5, 0.0, 10.0))
    }

    fn req_b() -> PathRequest {
        PathRequest::new(Vec3::new(1.5, 0.0, 10.0), Vec3::new(1.5, 0.0, 2.0))
    }

    #[test]
    fn submit_cancel_poll_without_a_tick_stays_bounded_and_preserves_fifo() {
        let mesh = test_mesh();
        let mut q = NavPathQueue::new(NavPathQueueConfig {
            max_requests: 3,
            batch_per_tick: 1,
            ..Default::default()
        });
        q.sync_mesh(Some(&mesh), None).unwrap();
        let initial_capacity = q.pending_fifo.capacity();
        let first = q.submit(req_a()).unwrap();
        let mut out = Vec::new();
        for _ in 0..4096 {
            let t = q.submit(req_b()).unwrap();
            assert!(q.cancel(t));
            assert_eq!(q.poll(t, &mut out), PollResult::Cancelled);
        }
        let last = q.submit(req_b()).unwrap();
        assert_eq!(q.pending_fifo.capacity(), initial_capacity);
        assert!(q.pending_fifo.len() <= q.slots.len());
        assert_eq!(q.step_tick(None), 1);
        assert_eq!(q.poll(first, &mut out), PollResult::Complete);
        assert_eq!(q.poll(last, &mut out), PollResult::Pending);
        assert_eq!(q.step_tick(None), 1);
        assert_eq!(q.poll(last, &mut out), PollResult::Complete);
    }

    #[test]
    fn tick_n_requests_deliver_on_tick_n_plus_1_and_consume_once() {
        let mesh = test_mesh();
        let jobs = ThreadPool::builder().workers(3).build().unwrap();
        let mut q = NavPathQueue::default();
        q.sync_mesh(Some(&mesh), Some(&jobs)).unwrap();

        let t0 = q.submit(req_a()).unwrap();
        let mut corners = Vec::new();
        assert_eq!(q.poll(t0, &mut corners), PollResult::Pending);
        assert!(corners.is_empty());

        assert_eq!(q.step_tick(Some(&jobs)), 1);
        let t1 = q.submit(req_b()).unwrap();
        // t0 delivered on tick 1; t1 submitted during tick 1 stays pending until tick 2.
        assert_eq!(q.poll(t0, &mut corners), PollResult::Complete);
        assert!(corners.len() >= 3);
        assert_eq!(q.poll(t0, &mut corners), PollResult::Invalid);
        assert!(corners.is_empty());
        assert_eq!(q.poll(t1, &mut corners), PollResult::Pending);

        assert_eq!(q.step_tick(Some(&jobs)), 1);
        assert_eq!(q.poll(t1, &mut corners), PollResult::Complete);
        assert!(corners.len() >= 3);
        assert_eq!(q.poll(t1, &mut corners), PollResult::Invalid);
        assert_eq!(q.active_slots(), 0);
        assert_eq!(q.used_result_bytes(), 0);
    }

    #[test]
    fn fixed_fifo_batch_per_tick_delivers_deterministically() {
        let mesh = test_mesh();
        let jobs = ThreadPool::builder().workers(3).build().unwrap();
        let mut q = NavPathQueue::new(NavPathQueueConfig {
            max_requests: 32,
            batch_per_tick: 4,
            max_result_bytes: 1024 * 1024,
            result_ttl_ticks: 60,
        });
        q.sync_mesh(Some(&mesh), Some(&jobs)).unwrap();

        let tickets: Vec<PathTicket> = (0..10)
            .map(|i| {
                q.submit(if i % 2 == 0 { req_a() } else { req_b() })
                    .unwrap()
            })
            .collect();
        let mut corners = Vec::new();

        // Tick 1 evaluates strictly 0..4.
        assert_eq!(q.step_tick(Some(&jobs)), 4);
        for &t in &tickets[0..4] {
            assert_eq!(q.poll(t, &mut corners), PollResult::Complete);
        }
        for &t in &tickets[4..10] {
            assert_eq!(q.poll(t, &mut corners), PollResult::Pending);
        }

        // Tick 2 evaluates strictly 4..8.
        assert_eq!(q.step_tick(Some(&jobs)), 4);
        for &t in &tickets[4..8] {
            assert_eq!(q.poll(t, &mut corners), PollResult::Complete);
        }
        for &t in &tickets[8..10] {
            assert_eq!(q.poll(t, &mut corners), PollResult::Pending);
        }

        // Tick 3 evaluates 8..10.
        assert_eq!(q.step_tick(Some(&jobs)), 2);
        for &t in &tickets[8..10] {
            assert_eq!(q.poll(t, &mut corners), PollResult::Complete);
        }
        assert_eq!(q.active_slots(), 0);
    }

    #[test]
    fn queue_full_enforces_request_and_memory_caps() {
        let mesh = test_mesh();
        let mut q = NavPathQueue::new(NavPathQueueConfig {
            max_requests: 2,
            batch_per_tick: 2,
            max_result_bytes: 1024 * 1024,
            result_ttl_ticks: 10,
        });
        q.sync_mesh(Some(&mesh), None).unwrap();

        let t0 = q.submit(req_a()).unwrap();
        let _t1 = q.submit(req_b()).unwrap();
        assert_eq!(q.submit(req_a()), Err(SubmitError::QueueFull));

        q.step_tick(None);
        let mut corners = Vec::new();
        assert_eq!(q.poll(t0, &mut corners), PollResult::Complete);
        // Slot freed -> submit succeeds again.
        let _t2 = q.submit(req_a()).unwrap();

        // Tight memory bound: once ready bytes reach max_result_bytes, new submits are rejected.
        let mut q_mem = NavPathQueue::new(NavPathQueueConfig {
            max_requests: 32,
            batch_per_tick: 4,
            max_result_bytes: 16,
            result_ttl_ticks: 10,
        });
        q_mem.sync_mesh(Some(&mesh), None).unwrap();
        let tm = q_mem.submit(req_a()).unwrap();
        q_mem.step_tick(None);
        assert!(q_mem.used_result_bytes() >= 16);
        assert_eq!(q_mem.submit(req_b()), Err(SubmitError::QueueFull));
        assert_eq!(q_mem.poll(tm, &mut corners), PollResult::Complete);
        assert_eq!(q_mem.used_result_bytes(), 0);
        assert!(q_mem.submit(req_b()).is_ok());
    }

    #[test]
    fn cancel_pending_and_ready_reports_cancelled_once_then_invalid() {
        let mesh = test_mesh();
        let mut q = NavPathQueue::default();
        q.sync_mesh(Some(&mesh), None).unwrap();

        let t_pending = q.submit(req_a()).unwrap();
        let t_ready = q.submit(req_b()).unwrap();
        assert!(q.cancel(t_pending));
        assert!(!q.cancel(t_pending)); // already cancelled

        // Cancelled pending item must NOT be evaluated by step_tick.
        assert_eq!(q.step_tick(None), 1);
        assert!(q.cancel(t_ready));
        assert_eq!(q.used_result_bytes(), 0);

        let mut corners = Vec::new();
        assert_eq!(q.poll(t_pending, &mut corners), PollResult::Cancelled);
        assert_eq!(q.poll(t_pending, &mut corners), PollResult::Invalid);
        assert_eq!(q.poll(t_ready, &mut corners), PollResult::Cancelled);
        assert_eq!(q.poll(t_ready, &mut corners), PollResult::Invalid);
        assert_eq!(q.active_slots(), 0);
    }

    #[test]
    fn mesh_change_and_removal_mark_pending_and_ready_stale() {
        let mesh1 = test_mesh();
        let mesh2 = test_mesh();
        let mut q = NavPathQueue::default();
        q.sync_mesh(Some(&mesh1), None).unwrap();

        let t_ready = q.submit(req_a()).unwrap();
        q.step_tick(None);
        let t_pending = q.submit(req_b()).unwrap();

        // Replace mesh (e.g. rebake or scene switch).
        assert!(q.sync_mesh(Some(&mesh2), None).unwrap());
        assert_eq!(q.used_result_bytes(), 0);
        assert_eq!(q.pending_len(), 0);

        let mut corners = Vec::new();
        assert_eq!(q.poll(t_ready, &mut corners), PollResult::Stale);
        assert_eq!(q.poll(t_ready, &mut corners), PollResult::Invalid);
        assert_eq!(q.poll(t_pending, &mut corners), PollResult::Stale);
        assert_eq!(q.poll(t_pending, &mut corners), PollResult::Invalid);

        // Removing mesh also marks active tickets stale and rejects new submissions.
        let t_removed = q.submit(req_a()).unwrap();
        assert!(q.sync_mesh(None, None).unwrap());
        assert_eq!(q.poll(t_removed, &mut corners), PollResult::Stale);
        assert_eq!(q.poll(t_removed, &mut corners), PollResult::Invalid);
        assert_eq!(q.submit(req_a()), Err(SubmitError::NoMesh));
    }

    #[test]
    fn ttl_expires_unpolled_results_and_reclaims_memory() {
        let mesh = test_mesh();
        let mut q = NavPathQueue::new(NavPathQueueConfig {
            max_requests: 8,
            batch_per_tick: 8,
            max_result_bytes: 1024 * 1024,
            result_ttl_ticks: 3,
        });
        q.sync_mesh(Some(&mesh), None).unwrap();

        let t = q.submit(req_a()).unwrap();
        q.step_tick(None); // ready with ttl = 3
        assert!(q.used_result_bytes() > 0);
        assert_eq!(q.active_slots(), 1);

        q.step_tick(None); // ttl = 2
        q.step_tick(None); // ttl = 1
        assert_eq!(q.active_slots(), 1);
        q.step_tick(None); // ttl = 0 -> evicted
        assert_eq!(q.active_slots(), 0);
        assert_eq!(q.used_result_bytes(), 0);

        let mut corners = Vec::new();
        assert_eq!(q.poll(t, &mut corners), PollResult::Invalid);
    }

    #[test]
    fn world_restore_invalidates_old_tickets_and_never_aliases_new_requests() {
        let mesh = test_mesh();
        let mut q = NavPathQueue::new(NavPathQueueConfig {
            max_requests: 1,
            batch_per_tick: 1,
            max_result_bytes: 1024 * 1024,
            result_ttl_ticks: 10,
        });
        q.sync_mesh(Some(&mesh), None).unwrap();

        let old = q.submit(req_a()).unwrap();
        q.step_tick(None);

        // World restore (save load / Play-Stop).
        q.reset_for_world_restore();
        assert_eq!(q.active_slots(), 0);
        assert_eq!(q.used_result_bytes(), 0);

        // New request reuses the exact same slot 0.
        let fresh = q.submit(req_b()).unwrap();
        q.step_tick(None);

        let mut corners = Vec::new();
        // Old ticket MUST return Invalid and MUST NOT consume or observe `fresh`.
        assert_eq!(q.poll(old, &mut corners), PollResult::Invalid);
        assert!(!q.cancel(old));
        assert_eq!(q.poll(fresh, &mut corners), PollResult::Complete);
        assert!(corners.len() >= 3);
    }

    #[test]
    fn invalid_coords_and_cross_queue_ticket_are_rejected() {
        let mesh = test_mesh();
        let mut q1 = NavPathQueue::default();
        let mut q2 = NavPathQueue::default();
        q1.sync_mesh(Some(&mesh), None).unwrap();
        q2.sync_mesh(Some(&mesh), None).unwrap();

        assert_eq!(
            q1.submit(PathRequest::new(Vec3::new(f32::NAN, 0.0, 0.0), Vec3::ZERO)),
            Err(SubmitError::InvalidCoords)
        );
        let t1 = q1.submit(req_a()).unwrap();
        q1.step_tick(None);

        let mut corners = Vec::new();
        assert_eq!(q2.poll(t1, &mut corners), PollResult::Invalid);
        assert!(!q2.cancel(t1));
        assert_eq!(q1.poll(t1, &mut corners), PollResult::Complete);
    }
}
