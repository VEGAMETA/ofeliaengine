//! Navigation (ADR 0103): where agents can walk, and how they get there.
//!
//! - **[`bake`]** makes a navigation mesh from level geometry (a triangle soup) for an
//!   agent of a height, radius, step and slope ([`BakeSettings`]): tiles baked in parallel
//!   by Recast. The result ([`NavMeshData`]) is Detour's tile blobs, what a pack keeps.
//! - **[`NavMesh`]** loads the tiles and answers queries with Detour, without allocating:
//!   - [`NavMesh::nearest`]: the nearest walkable point;
//!   - [`NavMesh::path`]: the corners of a path (A* over polygons, then string pulled);
//!   - [`NavMesh::raycast`]: how far a straight walk gets.
//!
//! Recast and Detour are vendored (`third_party/recastnavigation`, Zlib) behind
//! `csrc/shim.cpp`. Y is up, as in the engine.

#![deny(unsafe_op_in_unsafe_fn)]

use core::cell::UnsafeCell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use engine_core::jobs::ThreadPool;
use engine_core::math::Vec3;
use engine_core::sync::CachePadded;
use std::sync::{Arc, OnceLock};

mod ffi {
    use core::ffi::c_void;

    #[repr(C)]
    pub(crate) struct Bake {
        pub(crate) cell_size: f32,
        pub(crate) cell_height: f32,
        pub(crate) agent_height: f32,
        pub(crate) agent_radius: f32,
        pub(crate) agent_max_climb: f32,
        pub(crate) agent_max_slope: f32,
        pub(crate) region_min_size: i32,
        pub(crate) region_merge_size: i32,
        pub(crate) edge_max_len: f32,
        pub(crate) edge_max_error: f32,
        pub(crate) verts_per_poly: i32,
        pub(crate) detail_sample_dist: f32,
        pub(crate) detail_sample_max_error: f32,
        pub(crate) tile_size: i32,
    }

    #[repr(C)]
    pub(crate) struct EngineNavMesh {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub(crate) struct EngineNavQuery {
        _private: [u8; 0],
    }

    unsafe extern "C" {
        pub(crate) fn engine_nav_bake_tile(
            verts: *const f32,
            nverts: i32,
            tris: *const i32,
            ntris: i32,
            origin: *const f32,
            min_y: f32,
            max_y: f32,
            tx: i32,
            ty: i32,
            settings: *const Bake,
            out_size: *mut i32,
            status: *mut i32,
        ) -> *mut u8;
        pub(crate) fn engine_nav_free(data: *mut c_void);
        pub(crate) fn engine_nav_create(
            origin: *const f32,
            tile_width: f32,
            max_tiles: i32,
            max_polys: i32,
        ) -> *mut EngineNavMesh;
        pub(crate) fn engine_nav_destroy(nav: *mut EngineNavMesh);
        pub(crate) fn engine_nav_query_create(
            nav: *const EngineNavMesh,
            max_nodes: i32,
        ) -> *mut EngineNavQuery;
        pub(crate) fn engine_nav_query_destroy(q: *mut EngineNavQuery);
        pub(crate) fn engine_nav_poly_count(nav: *const EngineNavMesh) -> i32;
        pub(crate) fn engine_nav_edges(
            nav: *const EngineNavMesh,
            out: *mut f32,
            boundary: *mut u8,
            max: i32,
        ) -> i32;
        pub(crate) fn engine_nav_add_tile(
            nav: *mut EngineNavMesh,
            bytes: *const u8,
            size: i32,
        ) -> u32;
        pub(crate) fn engine_nav_nearest(
            q: *const EngineNavQuery,
            point: *const f32,
            extent: *const f32,
            out: *mut f32,
        ) -> i32;
        pub(crate) fn engine_nav_path(
            q: *mut EngineNavQuery,
            start: *const f32,
            end: *const f32,
            extent: *const f32,
            polys: *mut u64,
            max_polys: i32,
            out: *mut f32,
            max_points: i32,
            count: *mut i32,
        ) -> i32;
        pub(crate) fn engine_nav_raycast(
            q: *mut EngineNavQuery,
            start: *const f32,
            end: *const f32,
            extent: *const f32,
        ) -> f32;
    }
}

pub mod queue;
pub use queue::{NavPathQueue, NavPathQueueConfig, PathTicket, PollResult, SubmitError};

/// Default search half-extents (metres) used to snap query points onto the navigation mesh
/// in the player, Luau scripts, and the editor's Test Path tool.
pub const DEFAULT_EXTENT: Vec3 = Vec3::new(1.0, 2.0, 1.0);

/// How a navigation mesh is baked: the agent it is for, and how finely.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BakeSettings {
    /// Voxel size on the ground (m): a third or half of the agent's radius keeps narrow
    /// passages open.
    pub cell_size: f32,
    /// Voxel height (m): half of `agent_max_climb` or less.
    pub cell_height: f32,
    /// The agent's height (m): lower ceilings are not walkable.
    pub agent_height: f32,
    /// The agent's radius (m): the mesh keeps this far from walls.
    pub agent_radius: f32,
    /// The highest step it climbs (m).
    pub agent_max_climb: f32,
    /// The steepest slope it walks (degrees).
    pub agent_max_slope: f32,
    /// A tile's side in cells: tiles bake in parallel, and a change rebakes its own only.
    pub tile_cells: u32,
    /// Walkable islands smaller than this many cells across are dropped.
    pub region_min_cells: u32,
    /// Regions smaller than this many cells across are merged into their neighbours.
    pub region_merge_cells: u32,
    /// The longest polygon edge along a wall (m).
    pub edge_max_length: f32,
    /// How far a simplified wall may stray from the voxels (cells).
    pub edge_max_error: f32,
    /// The height detail's sample spacing (cells).
    pub detail_sample_distance: f32,
    /// How far the height detail may stray from the surface (cells).
    pub detail_sample_max_error: f32,
}

impl Default for BakeSettings {
    /// A human-sized agent: 1.8 m tall, 0.4 m wide-radius, 0.4 m steps, 45° slopes; cells of
    /// 0.15 × 0.1 m in tiles of 12 m.
    fn default() -> Self {
        Self {
            cell_size: 0.15,
            cell_height: 0.1,
            agent_height: 1.8,
            agent_radius: 0.4,
            agent_max_climb: 0.4,
            agent_max_slope: 45.0,
            tile_cells: 80,
            region_min_cells: 8,
            region_merge_cells: 20,
            edge_max_length: 12.0,
            edge_max_error: 1.3,
            detail_sample_distance: 6.0,
            detail_sample_max_error: 1.0,
        }
    }
}

impl BakeSettings {
    fn ffi(&self) -> ffi::Bake {
        ffi::Bake {
            cell_size: self.cell_size,
            cell_height: self.cell_height,
            agent_height: self.agent_height,
            agent_radius: self.agent_radius,
            agent_max_climb: self.agent_max_climb,
            agent_max_slope: self.agent_max_slope,
            region_min_size: self.region_min_cells as i32,
            region_merge_size: self.region_merge_cells as i32,
            edge_max_len: self.edge_max_length,
            edge_max_error: self.edge_max_error,
            verts_per_poly: 6,
            detail_sample_dist: self.detail_sample_distance,
            detail_sample_max_error: self.detail_sample_max_error,
            tile_size: self.tile_cells as i32,
        }
    }

    /// A tile's side in metres.
    pub fn tile_width(&self) -> f32 {
        self.tile_cells as f32 * self.cell_size
    }
}

/// One tile of a baked mesh: its place in the grid and Detour's blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavTile {
    /// Its column (along X).
    pub x: i32,
    /// Its row (along Z).
    pub y: i32,
    /// Detour's tile data.
    pub bytes: Vec<u8>,
}

/// A baked navigation mesh: tiles on a grid starting at `origin`.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct NavMeshData {
    /// The grid's corner (its lowest X and Z; Y unused).
    pub origin: [f32; 3],
    /// A tile's side (m).
    pub tile_width: f32,
    /// The tiles with something walkable in them.
    pub tiles: Vec<NavTile>,
}

/// Why a bake or a load failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NavError {
    /// The settings cannot bake (a size of zero, a tile too large).
    Settings(&'static str),
    /// Recast ran out of memory, or a step of its failed, on a tile.
    Bake {
        /// The tile's column and row.
        tile: (i32, i32),
    },
    /// Detour refused a tile (its status code).
    Tile(u32),
    /// Detour could not make the mesh or its query.
    Create,
}

impl core::fmt::Display for NavError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Settings(why) => write!(f, "navigation settings: {why}"),
            Self::Bake { tile } => write!(f, "baking navigation tile {tile:?} failed"),
            Self::Tile(status) => {
                write!(f, "Detour refused a navigation tile (status {status:#x})")
            }
            Self::Create => f.write_str("Detour could not make the navigation mesh"),
        }
    }
}

impl std::error::Error for NavError {}

/// Bakes `triangles` (indices into `vertices`, world space, counter-clockwise seen from
/// outside: only faces turned up can be walked on) into a navigation mesh for `settings`'
/// agent; the tiles in parallel on `jobs` when given.
pub fn bake(
    vertices: &[Vec3],
    triangles: &[[u32; 3]],
    settings: &BakeSettings,
    jobs: Option<&ThreadPool>,
) -> Result<NavMeshData, NavError> {
    engine_profiler::zone!("nav::bake");
    if !settings.cell_size.is_finite()
        || !settings.cell_height.is_finite()
        || settings.cell_size <= 0.0
        || settings.cell_height <= 0.0
        || settings.tile_cells == 0
    {
        return Err(NavError::Settings(
            "cell size, cell height and tile size must be positive",
        ));
    }
    if settings.tile_cells > 4096 {
        return Err(NavError::Settings("tiles of at most 4096 cells across"));
    }
    if vertices.is_empty() || triangles.is_empty() {
        return Ok(NavMeshData {
            tile_width: settings.tile_width(),
            ..NavMeshData::default()
        });
    }
    let (lo, hi) = vertices.iter().fold(
        (Vec3::splat(f32::MAX), Vec3::splat(f32::MIN)),
        |(lo, hi), &v| (lo.min(v), hi.max(v)),
    );
    let tile = settings.tile_width();
    let columns = (((hi.x - lo.x) / tile).ceil() as i32).max(1);
    let rows = (((hi.z - lo.z) / tile).ceil() as i32).max(1);
    // Each tile also rasterizes its border (the agent's radius and 3 cells), so its edges
    // match its neighbours'.
    let border = ((settings.agent_radius / settings.cell_size).ceil() + 3.0) * settings.cell_size;
    let mut per_tile: Vec<Vec<i32>> = vec![Vec::new(); (columns * rows) as usize];
    for (t, tri) in triangles.iter().enumerate() {
        let [a, b, c] = tri.map(|i| vertices.get(i as usize).copied().unwrap_or(Vec3::ZERO));
        let (min, max) = (a.min(b).min(c), a.max(b).max(c));
        let x0 = (((min.x - border - lo.x) / tile).floor() as i32).clamp(0, columns - 1);
        let x1 = (((max.x + border - lo.x) / tile).floor() as i32).clamp(0, columns - 1);
        let z0 = (((min.z - border - lo.z) / tile).floor() as i32).clamp(0, rows - 1);
        let z1 = (((max.z + border - lo.z) / tile).floor() as i32).clamp(0, rows - 1);
        for z in z0..=z1 {
            for x in x0..=x1 {
                per_tile[(z * columns + x) as usize].push(t as i32);
            }
        }
    }
    let flat: Vec<f32> = vertices.iter().flat_map(|v| v.to_array()).collect();
    let origin = [lo.x, lo.y, lo.z];
    let (min_y, max_y) = (lo.y - 1.0, hi.y + settings.agent_height + 1.0);
    let ffi_settings = settings.ffi();
    let results: Vec<OnceLock<Result<Option<NavTile>, NavError>>> =
        per_tile.iter().map(|_| OnceLock::new()).collect();
    let bake_one = |k: usize| {
        let (x, y) = (k as i32 % columns, k as i32 / columns);
        let list = &per_tile[k];
        let result = if list.is_empty() {
            Ok(None)
        } else {
            let tris: Vec<i32> = list
                .iter()
                .flat_map(|&t| triangles[t as usize].map(|i| i as i32))
                .collect();
            let (mut size, mut status) = (0i32, 0i32);
            // SAFETY: the arrays are alive for the call and sized as passed; the blob the
            // shim returns is copied, then freed by the shim's allocator.
            unsafe {
                let blob = ffi::engine_nav_bake_tile(
                    flat.as_ptr(),
                    vertices.len() as i32,
                    tris.as_ptr(),
                    list.len() as i32,
                    origin.as_ptr(),
                    min_y,
                    max_y,
                    x,
                    y,
                    &ffi_settings,
                    &mut size,
                    &mut status,
                );
                if blob.is_null() {
                    if status == 0 {
                        Ok(None)
                    } else {
                        Err(NavError::Bake { tile: (x, y) })
                    }
                } else {
                    let bytes = core::slice::from_raw_parts(blob, size as usize).to_vec();
                    ffi::engine_nav_free(blob.cast::<c_void>());
                    Ok(Some(NavTile { x, y, bytes }))
                }
            }
        };
        let _ = results[k].set(result);
    };
    match jobs {
        Some(jobs) => jobs.parallel_for(per_tile.len(), 1, |_, range| {
            for k in range {
                bake_one(k);
            }
        }),
        None => (0..per_tile.len()).for_each(bake_one),
    }
    let mut tiles = Vec::new();
    for r in results {
        if let Some(tile) = r.into_inner().unwrap_or(Ok(None))? {
            tiles.push(tile);
        }
    }
    Ok(NavMeshData {
        origin,
        tile_width: tile,
        tiles,
    })
}

/// How a path came out ([`NavMesh::path`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathStatus {
    /// To the target.
    Complete,
    /// To the reachable point nearest the target (it is on another island, or beyond the
    /// search's limit).
    Partial,
    /// None: the start or the target is not near the mesh.
    None,
}

/// What a straight walk along the mesh met ([`NavMesh::raycast`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Raycast {
    /// It reached the end.
    Reached,
    /// A wall, this fraction of the way.
    Blocked(f32),
    /// The start is not near the mesh.
    OffMesh,
}

/// Most polygons a path search keeps.
const MAX_POLYS: usize = 1024;
/// Most corners a path has.
const MAX_CORNERS: usize = 256;
/// Detour A* search node pool size per [`NavQuery`] context.
const MAX_SEARCH_NODES: i32 = 4096;

/// Owned immutable `dtNavMesh` (tiles added during construction, read-only thereafter).
static NEXT_MESH_ID: AtomicU64 = AtomicU64::new(1);

struct RawNavMesh {
    id: u64,
    raw: *mut ffi::EngineNavMesh,
    tiles: usize,
}

// SAFETY: `dtNavMesh` is never mutated after construction; ownership may move across threads.
unsafe impl Send for RawNavMesh {}
// SAFETY: `dtNavMesh` is immutable after construction; concurrent read-only queries from
// independent `dtNavMeshQuery` instances are thread-safe in Detour.
unsafe impl Sync for RawNavMesh {}

impl Drop for RawNavMesh {
    fn drop(&mut self) {
        // SAFETY: created by `engine_nav_create`, destroyed once when the last handle drops.
        unsafe { ffi::engine_nav_destroy(self.raw) };
    }
}

/// Shared, immutable navigation mesh handle (MT-5).
///
/// Cheap to clone (`Arc`-backed) and `Send + Sync`. Spawn independent [`NavQuery`] contexts
/// or a bounded [`NavQueryPool`] from it for parallel pathfinding without locking the mesh.
#[derive(Clone)]
pub struct SharedNavMesh {
    inner: Arc<RawNavMesh>,
}

impl core::fmt::Debug for SharedNavMesh {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SharedNavMesh")
            .field("tiles", &self.inner.tiles)
            .finish()
    }
}

impl SharedNavMesh {
    /// Loads `data`'s tiles into an immutable shared navigation mesh.
    pub fn new(data: &NavMeshData) -> Result<Self, NavError> {
        engine_profiler::zone!("nav::NavMesh::new");
        let max_tiles = data.tiles.len().max(1).next_power_of_two() as i32;
        // SAFETY: plain values; the returned pointer is checked for null.
        let raw = unsafe {
            ffi::engine_nav_create(data.origin.as_ptr(), data.tile_width, max_tiles, 0xFFFF)
        };
        if raw.is_null() {
            return Err(NavError::Create);
        }
        let inner = Arc::new(RawNavMesh {
            id: NEXT_MESH_ID.fetch_add(1, Ordering::Relaxed),
            raw,
            tiles: data.tiles.len(),
        });
        for tile in &data.tiles {
            // SAFETY: exclusive during construction; the shim copies bytes into Detour memory.
            let status = unsafe {
                ffi::engine_nav_add_tile(raw, tile.bytes.as_ptr(), tile.bytes.len() as i32)
            };
            if status & (1 << 31) != 0 {
                return Err(NavError::Tile(status));
            }
        }
        Ok(Self { inner })
    }

    /// Tiles loaded.
    pub fn tiles(&self) -> usize {
        self.inner.tiles
    }

    /// Walkable polygons across all loaded tiles.
    pub fn poly_count(&self) -> usize {
        // SAFETY: the mesh is alive and immutable.
        unsafe { ffi::engine_nav_poly_count(self.inner.raw).max(0) as usize }
    }

    /// The polygons' edges, for drawing, into `out` (cleared first): each edge's two ends
    /// and whether it is a boundary (a wall or a drop, no polygon beyond) rather than
    /// between two polygons; each inner edge once.
    pub fn edges(&self, out: &mut Vec<(Vec3, Vec3, bool)>) {
        out.clear();
        let mut room = 1024usize;
        loop {
            let mut ends = vec![0.0f32; room * 6];
            let mut boundary = vec![0u8; room];
            // SAFETY: the buffers hold `room` edges; the mesh is alive and immutable.
            let n = unsafe {
                ffi::engine_nav_edges(
                    self.inner.raw,
                    ends.as_mut_ptr(),
                    boundary.as_mut_ptr(),
                    room as i32,
                )
            } as usize;
            if n > room {
                room = n;
                continue;
            }
            out.extend((0..n).map(|k| {
                let e = &ends[k * 6..k * 6 + 6];
                (
                    Vec3::new(e[0], e[1], e[2]),
                    Vec3::new(e[3], e[4], e[5]),
                    boundary[k] != 0,
                )
            }));
            return;
        }
    }

    /// Creates an independent [`NavQuery`] context bound read-only to this mesh.
    pub fn query(&self) -> Result<NavQuery, NavError> {
        NavQuery::new(self.clone())
    }

    /// Creates a bounded [`NavQueryPool`] with `capacity` independent contexts (clamped to
    /// `1..=64`).
    pub fn query_pool(&self, capacity: usize) -> Result<NavQueryPool, NavError> {
        NavQueryPool::new(self.clone(), capacity)
    }

    /// Monotonic identifier unique to this loaded navigation mesh instance (never reused).
    #[must_use]
    pub fn id(&self) -> u64 {
        self.inner.id
    }

    /// Whether two handles point to the same underlying navigation mesh allocation.
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}

/// Independent Detour query context and reusable scratch buffers for one thread at a time
/// (MT-5).
///
/// Owns its own `dtNavMeshQuery` node pool and open list plus polygon/corner scratch buffers,
/// reading a shared immutable [`SharedNavMesh`]. Never shared concurrently across threads
/// (`!Sync`).
pub struct NavQuery {
    mesh: SharedNavMesh,
    raw: *mut ffi::EngineNavQuery,
    polys: Box<[u64; MAX_POLYS]>,
    corners: Box<[f32; MAX_CORNERS * 3]>,
    /// Reusable per-context output scratch used by [`NavQueryPool::find_paths_batch`].
    batch_corners: Vec<Vec3>,
    batch_entries: Vec<(usize, PathStatus, u32, u32)>,
}

// SAFETY: `NavQuery` exclusively owns its `dtNavMeshQuery` and buffers, and holds a
// `SharedNavMesh` (`Send + Sync`) keeping the immutable `dtNavMesh` alive.
unsafe impl Send for NavQuery {}

impl core::fmt::Debug for NavQuery {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NavQuery")
            .field("tiles", &self.mesh.tiles())
            .finish()
    }
}

impl NavQuery {
    /// Creates an independent query context over `mesh`.
    pub fn new(mesh: SharedNavMesh) -> Result<Self, NavError> {
        // SAFETY: `mesh.inner.raw` is alive and immutable.
        let raw = unsafe { ffi::engine_nav_query_create(mesh.inner.raw, MAX_SEARCH_NODES) };
        if raw.is_null() {
            return Err(NavError::Create);
        }
        Ok(Self {
            mesh,
            raw,
            polys: Box::new([0; MAX_POLYS]),
            corners: Box::new([0.0; MAX_CORNERS * 3]),
            batch_corners: Vec::with_capacity(512),
            batch_entries: Vec::with_capacity(128),
        })
    }

    /// The shared immutable mesh this context queries.
    pub fn mesh(&self) -> &SharedNavMesh {
        &self.mesh
    }

    /// The walkable point nearest `point`, within `extent` of it on each axis.
    pub fn nearest(&self, point: Vec3, extent: Vec3) -> Option<Vec3> {
        let mut out = [0.0f32; 3];
        // SAFETY: `findNearestPoly` is const in Detour and reads only the immutable mesh.
        let found = unsafe {
            ffi::engine_nav_nearest(
                self.raw,
                point.to_array().as_ptr(),
                extent.to_array().as_ptr(),
                out.as_mut_ptr(),
            )
        };
        (found != 0).then(|| Vec3::from(out))
    }

    /// A path from `from` to `to` (each taken to the mesh within `extent`): its corners into
    /// `out` (cleared first; start, the turns, the end), at most 256. Allocates nothing once
    /// `out` has room.
    pub fn path(&mut self, from: Vec3, to: Vec3, extent: Vec3, out: &mut Vec<Vec3>) -> PathStatus {
        out.clear();
        self.path_append(from, to, extent, out)
    }

    /// Same as [`Self::path`], appending corners to `out` without clearing it first.
    fn path_append(
        &mut self,
        from: Vec3,
        to: Vec3,
        extent: Vec3,
        out: &mut Vec<Vec3>,
    ) -> PathStatus {
        engine_profiler::zone!("nav::path");
        let mut count = 0i32;
        // SAFETY: `self.raw` is alive and exclusively borrowed; buffers match passed sizes.
        let result = unsafe {
            ffi::engine_nav_path(
                self.raw,
                from.to_array().as_ptr(),
                to.to_array().as_ptr(),
                extent.to_array().as_ptr(),
                self.polys.as_mut_ptr(),
                MAX_POLYS as i32,
                self.corners.as_mut_ptr(),
                MAX_CORNERS as i32,
                &mut count,
            )
        };
        for c in self.corners.chunks_exact(3).take(count.max(0) as usize) {
            out.push(Vec3::new(c[0], c[1], c[2]));
        }
        match result {
            1 => PathStatus::Complete,
            2 => PathStatus::Partial,
            _ => PathStatus::None,
        }
    }

    /// Runs `req`, appending corners into `self.batch_corners` and recording the entry in
    /// `self.batch_entries`.
    fn run_batch_request(&mut self, index: usize, req: PathRequest) {
        engine_profiler::zone!("nav::path");
        let off = self.batch_corners.len() as u32;
        let mut count = 0i32;
        // SAFETY: `self.raw` is alive and exclusively borrowed; buffers match passed sizes.
        let result = unsafe {
            ffi::engine_nav_path(
                self.raw,
                req.from.to_array().as_ptr(),
                req.to.to_array().as_ptr(),
                req.extent.to_array().as_ptr(),
                self.polys.as_mut_ptr(),
                MAX_POLYS as i32,
                self.corners.as_mut_ptr(),
                MAX_CORNERS as i32,
                &mut count,
            )
        };
        for c in self.corners.chunks_exact(3).take(count.max(0) as usize) {
            self.batch_corners.push(Vec3::new(c[0], c[1], c[2]));
        }
        let status = match result {
            1 => PathStatus::Complete,
            2 => PathStatus::Partial,
            _ => PathStatus::None,
        };
        let len = self.batch_corners.len() as u32 - off;
        self.batch_entries.push((index, status, off, len));
    }

    /// Walks a straight line along the mesh from `from` (taken to the mesh within `extent`)
    /// towards `to`.
    ///
    /// Note: Detour evaluates the ray in 2D XZ across connected polygons and ignores `to.y`,
    /// so [`Raycast::Reached`] confirms straight walkability along the mesh from `from`'s
    /// polygon to `(to.x, to.z)`, not 3D line of sight or arrival on a different floor.
    pub fn raycast(&mut self, from: Vec3, to: Vec3, extent: Vec3) -> Raycast {
        // SAFETY: valid pointers to three floats each; `self.raw` is exclusively borrowed.
        let t = unsafe {
            ffi::engine_nav_raycast(
                self.raw,
                from.to_array().as_ptr(),
                to.to_array().as_ptr(),
                extent.to_array().as_ptr(),
            )
        };
        if t < 0.0 {
            Raycast::OffMesh
        } else if t >= 1.0 {
            Raycast::Reached
        } else {
            Raycast::Blocked(t)
        }
    }
}

impl Drop for NavQuery {
    fn drop(&mut self) {
        // SAFETY: created by `engine_nav_query_create`, destroyed once before `self.mesh` drops.
        unsafe { ffi::engine_nav_query_destroy(self.raw) };
    }
}

/// Input parameters for one path query in [`NavQueryPool::find_paths_batch`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathRequest {
    /// Start position in world space.
    pub from: Vec3,
    /// Goal position in world space.
    pub to: Vec3,
    /// Search half-extents used to snap `from` and `to` onto the mesh.
    pub extent: Vec3,
}

impl PathRequest {
    /// Creates a request using [`DEFAULT_EXTENT`].
    #[must_use]
    pub fn new(from: Vec3, to: Vec3) -> Self {
        Self {
            from,
            to,
            extent: DEFAULT_EXTENT,
        }
    }
}

/// Reusable, flat output buffer filled by [`NavQueryPool::find_paths_batch`].
///
/// Preserves exact input order (`0..requests.len()`). Allocates nothing in steady state once
/// its internal vectors have reached peak batch capacity.
#[derive(Debug, Default)]
pub struct PathBatchOut {
    statuses: Vec<PathStatus>,
    ranges: Vec<(u32, u32)>,
    corners: Vec<Vec3>,
    /// Scratch mapping `request_index -> (context_slot, local_offset, corner_count)` used
    /// while compacting worker outputs in deterministic input order.
    remap: Vec<(u8, u32, u32)>,
}

impl PathBatchOut {
    /// Creates an empty output buffer.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            statuses: Vec::new(),
            ranges: Vec::new(),
            corners: Vec::new(),
            remap: Vec::new(),
        }
    }

    /// Number of path results stored from the most recent batch.
    #[must_use]
    pub fn len(&self) -> usize {
        self.statuses.len()
    }

    /// Whether the buffer holds no results.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.statuses.is_empty()
    }

    /// Clears all stored results while retaining allocated capacity.
    pub fn clear(&mut self) {
        self.statuses.clear();
        self.ranges.clear();
        self.corners.clear();
        self.remap.clear();
    }

    /// Status of request `index`.
    #[must_use]
    pub fn status(&self, index: usize) -> PathStatus {
        self.statuses[index]
    }

    /// Corner positions of request `index`.
    #[must_use]
    pub fn corners(&self, index: usize) -> &[Vec3] {
        let (off, len) = self.ranges[index];
        &self.corners[off as usize..(off + len) as usize]
    }

    /// Status and corners of request `index`, if in bounds.
    #[must_use]
    pub fn get(&self, index: usize) -> Option<(PathStatus, &[Vec3])> {
        let &status = self.statuses.get(index)?;
        Some((status, self.corners(index)))
    }

    /// Total number of corners stored across all results in this batch.
    #[must_use]
    pub fn total_corners(&self) -> usize {
        self.corners.len()
    }
}

/// Bounded pool of independent [`NavQuery`] contexts for parallel batch pathfinding (MT-5).
///
/// Each context owns its `dtNavMeshQuery` and scratch buffers. When fewer contexts are
/// available than worker threads, parallelism is capped to the available contexts without
/// creating temporary contexts and without workers blocking on each other.
pub struct NavQueryPool {
    mesh: SharedNavMesh,
    slots: Box<[UnsafeCell<NavQuery>]>,
    /// Bit `i` is `1` when `slots[i]` is free to claim.
    free_mask: CachePadded<AtomicU64>,
}

// SAFETY: `NavQueryPool` owns its `NavQuery` contexts and `SharedNavMesh` (`Send`).
unsafe impl Send for NavQueryPool {}
// SAFETY: `slots[i]` is accessed exclusively by the thread that cleared bit `i` in
// `free_mask` with an `Acquire` CAS, and released back with a `Release` OR.
unsafe impl Sync for NavQueryPool {}

impl core::fmt::Debug for NavQueryPool {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NavQueryPool")
            .field("capacity", &self.slots.len())
            .field("tiles", &self.mesh.tiles())
            .finish()
    }
}

/// RAII guard returning claimed context bitmask back to [`NavQueryPool::free_mask`] on drop.
struct ClaimGuard<'a> {
    pool: &'a NavQueryPool,
    mask: u64,
}

impl Drop for ClaimGuard<'_> {
    fn drop(&mut self) {
        if self.mask != 0 {
            self.pool.free_mask.fetch_or(self.mask, Ordering::Release);
        }
    }
}

/// Wrapper allowing disjoint `*mut NavQuery` pointers (guaranteed by `free_mask`) to cross
/// into `jobs.scope` tasks.
struct QuerySlotPtr(*mut NavQuery);

// SAFETY: each `QuerySlotPtr` points to a distinct `NavQuery` exclusively claimed via
// `free_mask` for the duration of the `jobs.scope` call.
unsafe impl Send for QuerySlotPtr {}

impl NavQueryPool {
    /// Default maximum number of Detour query contexts created by [`Self::for_pool`].
    pub const DEFAULT_MAX_CONTEXTS: usize = 8;
    /// Minimum batch size before fanning out across worker threads (batches smaller than this
    /// run inline on the calling thread).
    pub const PARALLEL_THRESHOLD: usize = 8;
    /// Default chunk size for medium batches (`< 512` requests).
    pub const GRAIN_SMALL: usize = 4;
    /// Default chunk size for large batches (`>= 512` requests).
    pub const GRAIN_LARGE: usize = 8;

    /// Creates a bounded pool with `capacity` contexts (clamped to `1..=64`).
    pub fn new(mesh: SharedNavMesh, capacity: usize) -> Result<Self, NavError> {
        let capacity = capacity.clamp(1, 64);
        let mut slots = Vec::with_capacity(capacity);
        for _ in 0..capacity {
            slots.push(UnsafeCell::new(NavQuery::new(mesh.clone())?));
        }
        let initial_mask = if capacity == 64 {
            u64::MAX
        } else {
            (1u64 << capacity) - 1
        };
        Ok(Self {
            mesh,
            slots: slots.into_boxed_slice(),
            free_mask: CachePadded::new(AtomicU64::new(initial_mask)),
        })
    }

    /// Creates a bounded pool sized to `jobs`'s participant count (`workers + 1`), capped at
    /// [`Self::DEFAULT_MAX_CONTEXTS`] (8).
    pub fn for_pool(mesh: SharedNavMesh, jobs: &ThreadPool) -> Result<Self, NavError> {
        let cap = (jobs.num_workers() + 1).clamp(1, Self::DEFAULT_MAX_CONTEXTS);
        Self::new(mesh, cap)
    }

    /// Number of Detour query contexts owned by this pool.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.slots.len()
    }

    /// The shared immutable mesh this pool queries.
    #[must_use]
    pub fn mesh(&self) -> &SharedNavMesh {
        &self.mesh
    }

    /// Atomically claims up to `max_count` currently free context indices without blocking or
    /// allocating. Returns `(claimed_bitmask, count)`.
    fn try_claim_up_to(&self, max_count: usize, out_indices: &mut [usize; 64]) -> (u64, usize) {
        if max_count == 0 {
            return (0, 0);
        }
        loop {
            let avail = self.free_mask.load(Ordering::Acquire);
            if avail == 0 {
                return (0, 0);
            }
            let mut take_mask = 0u64;
            let mut rem = avail;
            let mut count = 0usize;
            while rem != 0 && count < max_count {
                let bit = rem.trailing_zeros() as usize;
                out_indices[count] = bit;
                take_mask |= 1u64 << bit;
                rem &= rem - 1;
                count += 1;
            }
            if self
                .free_mask
                .compare_exchange_weak(
                    avail,
                    avail & !take_mask,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
            {
                return (take_mask, count);
            }
        }
    }

    /// Claims at least one context for the calling thread (only spinning on the caller if
    /// another thread concurrently owns every context in this pool; worker threads never wait).
    fn claim_for_batch(&self, desired: usize, out_indices: &mut [usize; 64]) -> (u64, usize) {
        loop {
            let (mask, count) = self.try_claim_up_to(desired, out_indices);
            if count > 0 {
                return (mask, count);
            }
            std::thread::yield_now();
        }
    }

    #[inline]
    fn slot_ptr(&self, idx: usize) -> QuerySlotPtr {
        QuerySlotPtr(self.slots[idx].get())
    }

    /// Single-threaded inline batch evaluation using one claimed context (fallback when no
    /// [`ThreadPool`] is supplied).
    pub fn find_paths_batch_inline(&self, requests: &[PathRequest], out: &mut PathBatchOut) {
        engine_profiler::zone!("nav::find_paths_batch_inline");
        out.clear();
        let n = requests.len();
        if n == 0 {
            return;
        }
        let mut indices = [0usize; 64];
        let (mask, _claimed) = self.claim_for_batch(1, &mut indices);
        let _guard = ClaimGuard { pool: self, mask };
        // SAFETY: `indices[0]` is exclusively claimed by `_guard`.
        let q = unsafe { &mut *self.slots[indices[0]].get() };
        out.statuses.reserve(n);
        out.ranges.reserve(n);
        for req in requests {
            let off = out.corners.len() as u32;
            let st = q.path_append(req.from, req.to, req.extent, &mut out.corners);
            let len = out.corners.len() as u32 - off;
            out.statuses.push(st);
            out.ranges.push((off, len));
        }
    }

    /// Computes paths for `requests` in parallel on `jobs`, writing results into `out` in
    /// exact input order (`0..requests.len()`).
    ///
    /// - Batches smaller than [`Self::PARALLEL_THRESHOLD`] (8) run inline on the calling
    ///   thread without waking workers.
    /// - Larger batches claim up to `min(capacity, workers + 1, chunks)` contexts upfront and
    ///   dispatch one task per claimed context pulling chunks of `4..8` queries dynamically.
    ///   Workers never wait on each other and no temporary contexts are created.
    /// - Allocates nothing in steady state once `out` and per-context scratch buffers are warm.
    pub fn find_paths_batch(
        &self,
        jobs: &ThreadPool,
        requests: &[PathRequest],
        out: &mut PathBatchOut,
    ) {
        engine_profiler::zone!("nav::find_paths_batch");
        out.clear();
        let n = requests.len();
        if n == 0 {
            return;
        }
        let grain = if n >= 512 {
            Self::GRAIN_LARGE
        } else {
            Self::GRAIN_SMALL
        };
        let desired = if n < Self::PARALLEL_THRESHOLD || self.capacity() == 1 {
            1
        } else {
            n.div_ceil(grain)
                .min(jobs.num_workers() + 1)
                .min(self.capacity())
                .max(1)
        };

        let mut indices = [0usize; 64];
        let (mask, claimed) = self.claim_for_batch(desired, &mut indices);
        let _guard = ClaimGuard { pool: self, mask };

        if claimed == 1 {
            // Inline single-context fast path: write directly into `out` with no compaction.
            // SAFETY: `indices[0]` is exclusively claimed by `_guard`.
            let q = unsafe { &mut *self.slots[indices[0]].get() };
            out.statuses.reserve(n);
            out.ranges.reserve(n);
            for req in requests {
                let off = out.corners.len() as u32;
                let st = q.path_append(req.from, req.to, req.extent, &mut out.corners);
                let len = out.corners.len() as u32 - off;
                out.statuses.push(st);
                out.ranges.push((off, len));
            }
            return;
        }

        // Parallel path: each of the `claimed` contexts runs independently on one participant
        // pulling chunks of `grain` requests from `next` until `n`.
        let next = CachePadded::new(AtomicUsize::new(0));
        let next_ref = &next;
        let run_worker = |q: &mut NavQuery| {
            q.batch_corners.clear();
            q.batch_entries.clear();
            loop {
                let start = next_ref.fetch_add(grain, Ordering::Relaxed);
                if start >= n {
                    break;
                }
                let end = (start + grain).min(n);
                for (i, &req) in requests.iter().enumerate().take(end).skip(start) {
                    q.run_batch_request(i, req);
                }
            }
        };

        let pool = self;
        jobs.scope(|s| {
            for &slot_idx in &indices[1..claimed] {
                let ptr = pool.slot_ptr(slot_idx);
                s.spawn(move || {
                    let ptr = ptr;
                    // SAFETY: `slot_idx` is exclusively claimed for this task.
                    let q = unsafe { &mut *ptr.0 };
                    run_worker(q);
                });
            }
            // Calling thread runs with `indices[0]` while workers run `indices[1..claimed]`.
            // SAFETY: `indices[0]` is exclusively claimed and disjoint from `indices[1..claimed]`.
            let q0 = unsafe { &mut *pool.slot_ptr(indices[0]).0 };
            run_worker(q0);
        });

        // Deterministic compaction into `out` in input index order `0..n`.
        out.statuses.resize(n, PathStatus::None);
        out.ranges.resize(n, (0, 0));
        out.remap.resize(n, (0, 0, 0));
        let mut total_corners = 0usize;
        for (local_ctx, &slot_idx) in indices[..claimed].iter().enumerate() {
            // SAFETY: `jobs.scope` has returned; all claimed contexts are exclusively ours.
            let q = unsafe { &*self.slots[slot_idx].get() };
            total_corners += q.batch_corners.len();
            for &(req_idx, st, off, len) in &q.batch_entries {
                out.statuses[req_idx] = st;
                out.remap[req_idx] = (local_ctx as u8, off, len);
            }
        }
        out.corners.reserve(total_corners);
        for i in 0..n {
            let (local_ctx, local_off, len) = out.remap[i];
            let dst_off = out.corners.len() as u32;
            if len > 0 {
                let slot_idx = indices[local_ctx as usize];
                // SAFETY: all claimed contexts are exclusively ours until `_guard` drops.
                let q = unsafe { &*self.slots[slot_idx].get() };
                let src = &q.batch_corners[local_off as usize..(local_off + len) as usize];
                out.corners.extend_from_slice(src);
            }
            out.ranges[i] = (dst_off, len);
        }
    }
}

/// A navigation mesh and its default single-threaded query over it (Detour).
///
/// Paths and raycasts take `&mut self` (they use the embedded [`NavQuery`]'s search state);
/// [`NavMesh::nearest`] takes `&self`. For parallel pathfinding over the same immutable
/// mesh, obtain a [`SharedNavMesh`] via [`NavMesh::share`] and build a [`NavQueryPool`].
pub struct NavMesh {
    shared: SharedNavMesh,
    query: NavQuery,
}

// SAFETY: `NavMesh` owns its `NavQuery` and `SharedNavMesh` (`Send`).
unsafe impl Send for NavMesh {}
// SAFETY: `&self` methods read only the immutable `SharedNavMesh` or Detour's const
// `findNearestPoly`, which touches none of `dtNavMeshQuery`'s mutable search state.
unsafe impl Sync for NavMesh {}

impl core::fmt::Debug for NavMesh {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("NavMesh")
            .field("tiles", &self.shared.tiles())
            .finish()
    }
}

impl NavMesh {
    /// Loads `data`'s tiles.
    pub fn new(data: &NavMeshData) -> Result<Self, NavError> {
        let shared = SharedNavMesh::new(data)?;
        let query = NavQuery::new(shared.clone())?;
        Ok(Self { shared, query })
    }

    /// Monotonic identifier unique to this loaded navigation mesh instance (never reused).
    #[must_use]
    pub fn id(&self) -> u64 {
        self.shared.id()
    }

    /// Returns a cheaply cloneable immutable handle to the underlying navigation mesh for
    /// independent [`NavQuery`] contexts or a [`NavQueryPool`].
    #[must_use]
    pub fn share(&self) -> SharedNavMesh {
        self.shared.clone()
    }

    pub(crate) fn shared_ref(&self) -> &SharedNavMesh {
        &self.shared
    }

    /// Tiles loaded.
    pub fn tiles(&self) -> usize {
        self.shared.tiles()
    }

    /// Walkable polygons across all loaded tiles.
    pub fn poly_count(&self) -> usize {
        self.shared.poly_count()
    }

    /// The polygons' edges, for drawing, into `out` (cleared first): each edge's two ends
    /// and whether it is a boundary (a wall or a drop, no polygon beyond) rather than
    /// between two polygons; each inner edge once.
    pub fn edges(&self, out: &mut Vec<(Vec3, Vec3, bool)>) {
        self.shared.edges(out);
    }

    /// The walkable point nearest `point`, within `extent` of it on each axis.
    pub fn nearest(&self, point: Vec3, extent: Vec3) -> Option<Vec3> {
        self.query.nearest(point, extent)
    }

    /// A path from `from` to `to` (each taken to the mesh within `extent`): its corners into
    /// `out` (cleared first; start, the turns, the end), at most 256. Allocates nothing once
    /// `out` has room.
    pub fn path(&mut self, from: Vec3, to: Vec3, extent: Vec3, out: &mut Vec<Vec3>) -> PathStatus {
        self.query.path(from, to, extent, out)
    }

    /// Walks a straight line along the mesh from `from` (taken to the mesh within `extent`)
    /// towards `to`.
    ///
    /// Note: Detour evaluates the ray in 2D XZ across connected polygons and ignores `to.y`,
    /// so [`Raycast::Reached`] confirms straight walkability along the mesh from `from`'s
    /// polygon to `(to.x, to.z)`, not 3D line of sight or arrival on a different floor.
    pub fn raycast(&mut self, from: Vec3, to: Vec3, extent: Vec3) -> Raycast {
        self.query.raycast(from, to, extent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncated_path_or_corner_buffers_report_partial_never_complete() {
        // An L-shaped walkable floor around a central cutout so a path requires >= 3 corners
        // and multiple polygons.
        let vertices = [
            // Bottom bar: x in [0, 12], z in [0, 4]
            Vec3::new(0.0, 0.0, 0.0),
            Vec3::new(0.0, 0.0, 4.0),
            Vec3::new(12.0, 0.0, 4.0),
            Vec3::new(12.0, 0.0, 0.0),
            // Right bar: x in [8, 12], z in [4, 12]
            Vec3::new(8.0, 0.0, 4.0),
            Vec3::new(8.0, 0.0, 12.0),
            Vec3::new(12.0, 0.0, 12.0),
            // Top bar: x in [0, 8], z in [8, 12]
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
        let settings = BakeSettings {
            tile_cells: 24,
            ..BakeSettings::default()
        };
        let data = bake(&vertices, &triangles, &settings, None).unwrap();
        let mut mesh = NavMesh::new(&data).unwrap();
        assert!(mesh.poly_count() > 0);
        let from = Vec3::new(1.5, 0.0, 2.0);
        let to = Vec3::new(1.5, 0.0, 10.0);
        let mut full = Vec::new();
        assert_eq!(
            mesh.path(from, to, DEFAULT_EXTENT, &mut full),
            PathStatus::Complete
        );
        assert!(
            full.len() >= 3,
            "expected at least 3 corners around the U-bend: {full:?}"
        );

        // Truncating max_points below the corner count must return 2 (Partial), never 1 (Complete).
        let mut polys = [0u64; MAX_POLYS];
        let mut out = [0.0f32; 2 * 3];
        let mut count = 0i32;
        // SAFETY: `mesh.query.raw` is alive and `polys`/`out` match the passed capacities.
        let result = unsafe {
            ffi::engine_nav_path(
                mesh.query.raw,
                from.to_array().as_ptr(),
                to.to_array().as_ptr(),
                DEFAULT_EXTENT.to_array().as_ptr(),
                polys.as_mut_ptr(),
                MAX_POLYS as i32,
                out.as_mut_ptr(),
                2,
                &mut count,
            )
        };
        assert_eq!(result, 2, "truncated straight-path buffer must be Partial");
        assert_eq!(count, 2);

        // Truncating max_polys to 1 must also return 2 (Partial), never 1 (Complete).
        let mut out_full = [0.0f32; MAX_CORNERS * 3];
        // SAFETY: `mesh.query.raw` is alive and `polys`/`out_full` match the passed capacities.
        let result_poly = unsafe {
            ffi::engine_nav_path(
                mesh.query.raw,
                from.to_array().as_ptr(),
                to.to_array().as_ptr(),
                DEFAULT_EXTENT.to_array().as_ptr(),
                polys.as_mut_ptr(),
                1,
                out_full.as_mut_ptr(),
                MAX_CORNERS as i32,
                &mut count,
            )
        };
        assert_eq!(result_poly, 2, "truncated polygon corridor must be Partial");
    }

    fn u_bend_data() -> NavMeshData {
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
            // Disconnected island at x in [20, 24]
            Vec3::new(20.0, 0.0, 0.0),
            Vec3::new(20.0, 0.0, 4.0),
            Vec3::new(24.0, 0.0, 4.0),
            Vec3::new(24.0, 0.0, 0.0),
        ];
        let triangles = [
            [0, 1, 2],
            [0, 2, 3],
            [4, 5, 6],
            [4, 6, 2],
            [7, 8, 5],
            [7, 5, 4],
            [9, 10, 11],
            [9, 11, 12],
        ];
        bake(
            &vertices,
            &triangles,
            &BakeSettings {
                tile_cells: 24,
                ..BakeSettings::default()
            },
            None,
        )
        .unwrap()
    }

    #[test]
    fn parallel_batch_matches_single_threaded_bit_for_bit() {
        let data = u_bend_data();
        let mut sync_mesh = NavMesh::new(&data).unwrap();
        let shared = sync_mesh.share();
        let jobs = ThreadPool::builder().workers(4).build().unwrap();
        jobs.register_current_thread().unwrap();

        let requests: Vec<PathRequest> = (0..128)
            .map(|i| match i % 4 {
                0 => PathRequest::new(Vec3::new(1.5, 0.0, 2.0), Vec3::new(1.5, 0.0, 10.0)),
                1 => PathRequest::new(Vec3::new(10.0, 0.0, 2.0), Vec3::new(2.0, 0.0, 10.0)),
                2 => PathRequest::new(Vec3::new(1.5, 0.0, 2.0), Vec3::new(22.0, 0.0, 2.0)),
                _ => PathRequest::new(Vec3::new(-50.0, 0.0, -50.0), Vec3::new(1.5, 0.0, 2.0)),
            })
            .collect();

        let pool = NavQueryPool::for_pool(shared, &jobs).unwrap();
        assert_eq!(pool.capacity(), 5);

        let mut batch_out = PathBatchOut::new();
        let mut expected = Vec::new();
        for &n in &[0usize, 1, 7, 8, 33, 128] {
            pool.find_paths_batch(&jobs, &requests[..n], &mut batch_out);
            assert_eq!(batch_out.len(), n);
            for (i, req) in requests[..n].iter().enumerate() {
                let st = sync_mesh.path(req.from, req.to, req.extent, &mut expected);
                assert_eq!(batch_out.status(i), st, "status mismatch at n={n} i={i}");
                assert_eq!(
                    batch_out.corners(i),
                    expected.as_slice(),
                    "corners mismatch at n={n} i={i}"
                );
            }
        }
        jobs.unregister_current_thread();
    }

    #[test]
    fn bounded_pool_caps_parallelism_and_handles_concurrent_batches_without_deadlock() {
        let data = u_bend_data();
        let mesh = NavMesh::new(&data).unwrap();
        let shared = mesh.share();
        // Drop the original `NavMesh`; `SharedNavMesh` must remain valid.
        drop(mesh);

        // Deliberately smaller context count (2) than worker threads (4).
        let pool = Arc::new(shared.query_pool(2).unwrap());
        let jobs = Arc::new(ThreadPool::builder().workers(4).build().unwrap());
        let requests: Vec<PathRequest> = (0..64)
            .map(|i| {
                if i % 2 == 0 {
                    PathRequest::new(Vec3::new(1.5, 0.0, 2.0), Vec3::new(1.5, 0.0, 10.0))
                } else {
                    PathRequest::new(Vec3::new(1.5, 0.0, 10.0), Vec3::new(1.5, 0.0, 2.0))
                }
            })
            .collect();

        // Two external threads firing concurrent batches into the same 2-context pool.
        let p1 = Arc::clone(&pool);
        let j1 = Arc::clone(&jobs);
        let r1 = requests.clone();
        let t1 = std::thread::spawn(move || {
            let mut out = PathBatchOut::new();
            for _ in 0..8 {
                p1.find_paths_batch(&j1, &r1, &mut out);
                assert_eq!(out.len(), r1.len());
                assert!(out.statuses.iter().all(|&s| s == PathStatus::Complete));
            }
        });
        let mut out2 = PathBatchOut::new();
        for _ in 0..8 {
            pool.find_paths_batch(&jobs, &requests, &mut out2);
            assert_eq!(out2.len(), requests.len());
            assert!(out2.statuses.iter().all(|&s| s == PathStatus::Complete));
        }
        t1.join().unwrap();
        // Every context must have been returned to `free_mask`.
        assert_eq!(pool.free_mask.load(Ordering::Acquire), 0b11);
    }
}
