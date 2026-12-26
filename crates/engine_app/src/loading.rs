//! Assets made in the background (ADR 0108's E4-4): glTF files read and imported, their
//! meshes put together, their textures read, decoded and given their mip levels, on a
//! thread of their own with a pool of workers below normal priority. The frame's thread
//! gives the jobs and takes back each result as soon as it is done; it makes the GPU's
//! meshes and textures from them, whose copies the pools spread over frames.
//!
//! With a derived data cache (E4-8) a texture is loaded from it compressed when an earlier
//! run stored it there. Otherwise it is made uncompressed as before, and compressed (BC7,
//! BC5 for normal maps) on a second thread whose pool runs below the loading's priority,
//! so compression never holds a load back; the result goes into the cache and comes back
//! to the frame, which swaps it in.
//!
//! Models' colliders (ADR 0117) are cooked on a third thread, below the loading's priority:
//! a prop's convex parts can take seconds, and the frame that waits for a scene's assets
//! does not wait for them.
//!
//! Each thread is started with its first job: a player whose scenes use no glTF file never
//! has them.

use crate::assets::{
    CookedColliders, GltfFile, TextureKey, cook_model_colliders, gltf_mesh, gltf_primitives,
    open_gltf,
};
use crate::skins::{Rig, SkinPart};
use engine_assets::{
    DerivedDataCache, EncodedTexture, TextureImage, TextureSource, build_mips, cached_texture,
    decode_image, import_texture, read_texture,
};
use engine_core::jobs::ThreadPool;
use engine_core::spsc;
use engine_render::mesh::{OwnedMeshData, VertexAttributes, encode_attributes};
use engine_scene::{AssetId, AssetMeta, AssetRef, TextureCompression};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread::JoinHandle;

/// Shared, lazily created background CPU worker pool bounded by `clamp(P / 2, 1, 4)`
/// available physical cores at `BelowNormal` priority (MT-10).
///
/// Heavy CPU background lanes (texture BC7/BC5 compression, collider convex cooking, editor
/// navigation baking) share this single pool so simultaneous background workloads cannot
/// oversubscribe the foreground frame thread (`Player::jobs`) or WASAPI audio. Blocking file
/// I/O (`Kind::Load`, pack streaming I/O, `.navmesh` disk writer) stays on separate
/// lightweight threads so I/O waits never stall CPU workers and interactive loads are never
/// starved by multi-second background bakes.
#[derive(Clone, Default)]
pub(crate) struct BackgroundJobs {
    pool: Arc<Mutex<Option<Arc<ThreadPool>>>>,
}

impl BackgroundJobs {
    /// Returns the shared background CPU pool, creating it lazily on first use.
    pub(crate) fn pool(&self) -> std::io::Result<Arc<ThreadPool>> {
        let mut slot = self
            .pool
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(pool) = slot.as_ref() {
            return Ok(Arc::clone(pool));
        }
        let workers = default_background_workers();
        let pool = Arc::new(
            ThreadPool::builder()
                .workers(workers)
                .external_participants(8)
                .thread_name("engine-bg-cpu")
                .on_thread_start(|_| set_priority(Priority::BelowNormal))
                .build()
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?,
        );
        *slot = Some(Arc::clone(&pool));
        Ok(pool)
    }
}

/// Default worker count for the unified background CPU pool (MT-10):
/// `clamp(P / 2, 1, 4)` over available physical cores (`ENGINE_BG_WORKERS` overrides).
pub(crate) fn default_background_workers() -> usize {
    if let Ok(raw) = std::env::var("ENGINE_BG_WORKERS")
        && let Ok(n) = raw.trim().parse::<usize>()
        && n > 0
    {
        return n.clamp(1, ThreadPool::max_participants().saturating_sub(8).max(1));
    }
    let fallback_logical =
        std::thread::available_parallelism().map_or(2, core::num::NonZeroUsize::get);
    #[cfg(windows)]
    let avail_physical = engine_platform::cpu::CpuTopology::query()
        .ok()
        .map(|t| t.available_for_process().physical_cores(None))
        .filter(|&p| p > 0)
        .unwrap_or_else(|| (fallback_logical / 2).max(1));
    #[cfg(not(windows))]
    let avail_physical = (fallback_logical / 2).max(1);
    (avail_physical / 2).clamp(1, 4)
}

/// Jobs a thread's queue holds at once (more wait on the frame's side).
const QUEUE: usize = 256;

/// Work for the loader. `generation` is the file's when the job was given: a file read
/// again since makes its result stale.
pub(crate) enum Job {
    /// Read and import glTF file `file` at `path` (under the root), its id checked against
    /// its `.meta`.
    Import {
        file: AssetId,
        path: String,
        generation: u32,
    },
    /// Mesh `mesh` of an imported file as one mesh.
    Mesh {
        asset: AssetRef,
        file: Arc<GltfFile>,
        mesh: usize,
        generation: u32,
    },
    /// Mesh `mesh` of an imported file as a mesh per primitive (a model with material
    /// slots, ADR 0115).
    Primitives {
        asset: AssetRef,
        file: Arc<GltfFile>,
        mesh: usize,
        generation: u32,
    },
    /// Mesh `mesh` of an imported file skinned (ADR 0124's E12-1a): its parts (the whole
    /// mesh, or a part per primitive with `split`) with their influences, and its rig.
    Skin {
        asset: AssetRef,
        split: bool,
        file: Arc<GltfFile>,
        mesh: usize,
        generation: u32,
    },
    /// A texture of an imported file read, decoded and given its levels for its use, or
    /// loaded compressed from `cache` when an earlier run stored it there.
    Texture {
        key: TextureKey,
        file: Arc<GltfFile>,
        cache: Option<Arc<DerivedDataCache>>,
        generation: u32,
    },
    /// An image file (a material type's texture parameter, ADR 0120's E10-1b) read,
    /// decoded and given its levels for its use, or loaded compressed from `cache`.
    Image {
        key: TextureKey,
        path: PathBuf,
        cache: Option<Arc<DerivedDataCache>>,
        generation: u32,
    },
    /// A texture made uncompressed, compressed into `cache` (on the compressing thread):
    /// its image read again from `source`, beside the glTF file in `dir`.
    Compress {
        key: TextureKey,
        source: Source,
        cache: Arc<DerivedDataCache>,
        generation: u32,
    },
    /// The colliders of every mesh of glTF file `file` (on the cooking thread), convex
    /// parts from `cache` when it has them.
    Colliders {
        file: AssetId,
        gltf: Arc<GltfFile>,
        cache: Option<Arc<DerivedDataCache>>,
        generation: u32,
    },
}

/// Where a texture's image is read from: the glTF file's texture, and the file's folder
/// (its file itself not kept: a texture waiting to be compressed holds its image only).
pub(crate) struct Source {
    texture: TextureSource,
    dir: PathBuf,
}

/// A texture as the loader made it.
pub(crate) enum Made {
    /// Decoded and given its levels, uncompressed. `compress`: where its image is, to be
    /// compressed from, when there is a cache (which did not have it).
    Decoded {
        image: TextureImage,
        compress: Option<Source>,
    },
    /// Compressed, from the cache.
    Cached(EncodedTexture),
}

/// A job's result.
pub(crate) enum Done {
    Imported {
        file: AssetId,
        generation: u32,
        result: Result<Arc<GltfFile>, String>,
    },
    /// The mesh and its vertices' attributes encoded as the geometry pool keeps them.
    Mesh {
        asset: AssetRef,
        generation: u32,
        result: Result<(OwnedMeshData, Vec<VertexAttributes>), String>,
    },
    /// Each primitive's, in the mesh's order.
    Primitives {
        asset: AssetRef,
        generation: u32,
        result: Result<Vec<(OwnedMeshData, Vec<VertexAttributes>)>, String>,
    },
    /// A skinned mesh's parts and rig.
    Skin {
        asset: AssetRef,
        split: bool,
        generation: u32,
        result: Result<(Vec<SkinPart>, Arc<Rig>), String>,
    },
    Texture {
        key: TextureKey,
        generation: u32,
        result: Result<Made, String>,
    },
    Compressed {
        key: TextureKey,
        generation: u32,
        result: Result<EncodedTexture, String>,
    },
    Colliders {
        file: AssetId,
        generation: u32,
        result: Result<CookedColliders, String>,
    },
}

/// What a thread of the loader does.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Reads, imports and decodes: each job on a worker of its pool.
    Load,
    /// Compresses textures two at a time, each over every worker of its pool (one reads
    /// and filters its levels while the other's blocks keep the workers busy), the thread
    /// helping; it runs below the loading's priority.
    Compress,
    /// Cooks colliders: each job on a worker of its pool, below the loading's priority.
    Cook,
}

/// The loader: its threads, the jobs going to them and the results coming back.
pub(crate) struct Loader {
    root: PathBuf,
    bg_cpu: BackgroundJobs,
    loading: Lane,
    compressing: Lane,
    cooking: Lane,
}

/// A thread of the loader, its jobs and its results.
struct Lane {
    kind: Kind,
    running: Option<Running>,
    /// Jobs not yet in the queue (it was full).
    backlog: VecDeque<Job>,
    /// Jobs given and not yet taken back.
    in_flight: usize,
    /// No thread could start: jobs are done where they are given (compression fails),
    /// their results kept here.
    here: Option<VecDeque<Done>>,
}

struct Running {
    jobs: spsc::Producer<Job>,
    done: mpsc::Receiver<Done>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Loader {
    /// A loader sharing `bg_cpu` with other engine/editor background CPU tasks (MT-10).
    pub(crate) fn new_with_bg_jobs(root: PathBuf, bg_cpu: BackgroundJobs) -> Self {
        Self {
            root,
            bg_cpu,
            loading: Lane::new(Kind::Load),
            compressing: Lane::new(Kind::Compress),
            cooking: Lane::new(Kind::Cook),
        }
    }

    /// Gives `job` to the loader: compression to its compressing thread, colliders to its
    /// cooking thread, the rest to its loading thread.
    pub(crate) fn give(&mut self, job: Job) {
        let lane = match job {
            Job::Compress { .. } => &mut self.compressing,
            Job::Colliders { .. } => &mut self.cooking,
            _ => &mut self.loading,
        };
        lane.in_flight += 1;
        lane.backlog.push_back(job);
        lane.send(&self.root, &self.bg_cpu);
    }

    /// Discard work for a file about to be reloaded, before its new jobs are
    /// submitted. Jobs already handed to a worker still produce a result.
    /// The generation check in Assets rejects those results on arrival.
    pub(crate) fn discard_pending(&mut self, file: AssetId) {
        for lane in [&mut self.loading, &mut self.compressing, &mut self.cooking] {
            let before = lane.backlog.len();
            lane.backlog.retain(|job| {
                let owner = match job {
                    Job::Import { file, .. } | Job::Colliders { file, .. } => *file,
                    Job::Mesh { asset, .. }
                    | Job::Primitives { asset, .. }
                    | Job::Skin { asset, .. } => asset.file,
                    Job::Texture { key, .. }
                    | Job::Image { key, .. }
                    | Job::Compress { key, .. } => key.file,
                };
                owner != file
            });
            lane.in_flight -= before - lane.backlog.len();
        }
    }

    /// Whether loading jobs are given and not taken back (compression and colliders
    /// aside).
    pub(crate) fn busy(&self) -> bool {
        self.loading.in_flight > 0
    }

    /// Textures given to be compressed and not taken back.
    pub(crate) fn compressing(&self) -> usize {
        self.compressing.in_flight
    }

    /// Appends the results come back since the last call to `out`.
    pub(crate) fn take(&mut self, out: &mut Vec<Done>) {
        self.loading.take(out, &self.root, &self.bg_cpu);
        self.compressing.take(out, &self.root, &self.bg_cpu);
        self.cooking.take(out, &self.root, &self.bg_cpu);
    }

    /// Waits a moment for loading results (the frame waiting for its assets): until one
    /// comes or a fraction of a millisecond passes.
    pub(crate) fn wait(&mut self, out: &mut Vec<Done>) {
        if let Some(running) = &self.loading.running
            && let Ok(done) = running
                .done
                .recv_timeout(std::time::Duration::from_micros(500))
        {
            self.loading.in_flight -= 1;
            out.push(done);
        }
        self.take(out);
    }
}

impl Lane {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            running: None,
            backlog: VecDeque::new(),
            in_flight: 0,
            here: None,
        }
    }

    /// Appends the lane's results come back to `out`.
    fn take(&mut self, out: &mut Vec<Done>, root: &Path, bg_cpu: &BackgroundJobs) {
        if let Some(running) = &self.running {
            while let Ok(done) = running.done.try_recv() {
                self.in_flight -= 1;
                out.push(done);
            }
        }
        if let Some(here) = &mut self.here {
            self.in_flight -= here.len();
            out.extend(here.drain(..));
        }
        self.send(root, bg_cpu);
    }

    /// The backlog into the queue, the thread started for the first job.
    fn send(&mut self, root: &Path, bg_cpu: &BackgroundJobs) {
        if self.backlog.is_empty() {
            return;
        }
        if let Some(here) = &mut self.here {
            for job in self.backlog.drain(..) {
                here.push_back(match job {
                    // Not on the frame's thread: seconds a texture, or a prop's parts.
                    Job::Compress { .. } => failed(&job, "no thread to compress it on"),
                    Job::Colliders { .. } => failed(&job, "no thread to cook them on"),
                    job => run_caught(job, root, None),
                });
            }
            return;
        }
        let running = match &mut self.running {
            Some(running) => running,
            None => match start(root.to_path_buf(), self.kind, bg_cpu) {
                Ok(running) => self.running.insert(running),
                Err(e) => {
                    // No thread: the jobs are done where they are given.
                    log::warn!(target: "engine_app::assets", "the loading thread: {e}");
                    self.here = Some(VecDeque::new());
                    return self.send(root, bg_cpu);
                }
            },
        };
        let mut sent = false;
        while let Some(job) = self.backlog.pop_front() {
            if let Err(job) = running.jobs.push(job) {
                self.backlog.push_front(job);
                break;
            }
            sent = true;
        }
        if sent && let Some(thread) = &running.thread {
            thread.thread().unpark();
        }
    }
}

impl Drop for Loader {
    /// The threads told to stop. The loading one is waited for (its jobs are short); the
    /// compressing and cooking ones are not: they stop after the textures they compress or
    /// the files they cook, which can take seconds, and an exit does not wait for them (a
    /// cache entry is written whole or not at all, ADR 0041).
    fn drop(&mut self) {
        for lane in [&self.loading, &self.compressing, &self.cooking] {
            if let Some(running) = &lane.running {
                running.stop.store(true, Ordering::Release);
                if let Some(thread) = &running.thread {
                    thread.thread().unpark();
                }
            }
        }
        if let Some(thread) = self
            .loading
            .running
            .as_mut()
            .and_then(|running| running.thread.take())
        {
            let _ = thread.join();
        }
    }
}

/// A loader's thread: takes every job given, runs them on its pool and sends each result
/// back once done; parks while there is nothing to do. The compressing thread stops
/// between two pairs of textures when the loader goes.
///
/// MT-10 separation of blocking I/O and CPU compute:
/// - `Kind::Load` runs on a lightweight dedicated 2-worker `BelowNormal` I/O+decode pool so
///   blocking `std::fs::read` calls never stall the background CPU pool and interactive loads
///   never wait behind multi-second compression, cooking, or navmesh baking.
/// - `Kind::Compress` and `Kind::Cook` share the single unified `bg_cpu` pool
///   (`clamp(P / 2, 1, 4)` `BelowNormal` workers) without registering their coordinators, so
///   all heavy background CPU work stays strictly within one bounded budget.
fn start(root: PathBuf, kind: Kind, bg_cpu: &BackgroundJobs) -> std::io::Result<Running> {
    let (name, priority) = match kind {
        Kind::Load => ("engine-load", Priority::BelowNormal),
        Kind::Compress => ("engine-compress", Priority::Lowest),
        Kind::Cook => ("engine-cook", Priority::Lowest),
    };
    let pool: Arc<ThreadPool> = match kind {
        Kind::Load => Arc::new(
            ThreadPool::builder()
                .workers(2)
                .thread_name("engine-load-io")
                .on_thread_start(move |_| set_priority(Priority::BelowNormal))
                .build()
                .map_err(|e| std::io::Error::other(format!("{e:?}")))?,
        ),
        Kind::Compress | Kind::Cook => bg_cpu.pool()?,
    };
    let (jobs, mut incoming) = spsc::channel::<Job>(QUEUE);
    let (done, results) = mpsc::channel::<Done>();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop);
    let thread = std::thread::Builder::new()
        .name(String::from(name))
        .spawn(move || {
            set_priority(priority);
            let mut batch = Vec::new();
            while !stopping.load(Ordering::Acquire) {
                while let Some(job) = incoming.pop() {
                    batch.push(job);
                }
                if batch.is_empty() {
                    // Drop unparks us even if the stop arrives just before park.
                    std::thread::park();
                    continue;
                }
                let (root, done, stopping) = (&root, &done, &*stopping);
                match kind {
                    Kind::Load | Kind::Cook => pool.scope(|s| {
                        for job in batch.drain(..) {
                            s.spawn(move || {
                                run_if_live(stopping, job, root, None, done);
                            });
                        }
                    }),
                    Kind::Compress => {
                        while !batch.is_empty() && !stopping.load(Ordering::Acquire) {
                            let pool = pool.as_ref();
                            let two = batch.len().min(2);
                            pool.scope(|s| {
                                for job in batch.drain(..two) {
                                    s.spawn(move || {
                                        run_if_live(stopping, job, root, Some(pool), done);
                                    });
                                }
                            });
                        }
                        // The loader gone: the rest is not compressed.
                        batch.clear();
                    }
                }
            }
        })?;
    Ok(Running {
        jobs,
        done: results,
        stop,
        thread: Some(thread),
    })
}

/// The failure of `job`, for `why`.
fn failed(job: &Job, why: &str) -> Done {
    let why = String::from(why);
    match job {
        Job::Import {
            file, generation, ..
        } => Done::Imported {
            file: *file,
            generation: *generation,
            result: Err(why),
        },
        Job::Mesh {
            asset, generation, ..
        } => Done::Mesh {
            asset: *asset,
            generation: *generation,
            result: Err(why),
        },
        Job::Primitives {
            asset, generation, ..
        } => Done::Primitives {
            asset: *asset,
            generation: *generation,
            result: Err(why),
        },
        Job::Skin {
            asset,
            split,
            generation,
            ..
        } => Done::Skin {
            asset: *asset,
            split: *split,
            generation: *generation,
            result: Err(why),
        },
        Job::Texture {
            key, generation, ..
        } => Done::Texture {
            key: *key,
            generation: *generation,
            result: Err(why),
        },
        Job::Image {
            key, generation, ..
        } => Done::Texture {
            key: *key,
            generation: *generation,
            result: Err(why),
        },
        Job::Compress {
            key, generation, ..
        } => Done::Compressed {
            key: *key,
            generation: *generation,
            result: Err(why),
        },
        Job::Colliders {
            file, generation, ..
        } => Done::Colliders {
            file: *file,
            generation: *generation,
            result: Err(why),
        },
    }
}

/// The loader can go away while a batch waits on a pool. Skip work the
/// worker has not started yet. A live loader always receives a completion,
/// including for failures, to balance the lane's in-flight count.
fn run_if_live(
    stopping: &AtomicBool,
    job: Job,
    root: &Path,
    pool: Option<&ThreadPool>,
    done: &mpsc::Sender<Done>,
) {
    if !stopping.load(Ordering::Acquire) {
        let _ = done.send(run_caught(job, root, pool));
    }
}

/// A job done, a panic in it (a file the importer or a decoder trips on) its failure.
/// Compression runs over `pool`'s workers when given.
fn run_caught(job: Job, root: &Path, pool: Option<&ThreadPool>) -> Done {
    let failure = failed(&job, "loading it failed (a panic, in the log)");
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(job, root, pool)))
        .unwrap_or(failure)
}

/// The encoded image at `source`.
fn texture_bytes(source: &Source) -> Result<Vec<u8>, String> {
    read_texture(&source.texture, Some(&source.dir)).map_err(|e| e.to_string())
}

/// A job done.
fn run(job: Job, root: &Path, pool: Option<&ThreadPool>) -> Done {
    match job {
        Job::Import {
            file,
            path,
            generation,
        } => {
            engine_profiler::zone!("assets::load::import");
            Done::Imported {
                file,
                generation,
                result: open_gltf(root, &path, file).map(Arc::new),
            }
        }
        Job::Mesh {
            asset,
            file,
            mesh,
            generation,
        } => {
            engine_profiler::zone!("assets::load::mesh");
            let result = file
                .scene
                .meshes
                .get(mesh)
                .map(|mesh| {
                    let data = gltf_mesh(mesh, file.meta.model.applied_scale());
                    let mut attributes = Vec::with_capacity(data.positions.len());
                    encode_attributes(&data.as_data(), &mut attributes);
                    (data, attributes)
                })
                .ok_or_else(|| String::from("the file has no such mesh"));
            Done::Mesh {
                asset,
                generation,
                result,
            }
        }
        Job::Primitives {
            asset,
            file,
            mesh,
            generation,
        } => {
            engine_profiler::zone!("assets::load::primitives");
            let scale = file.meta.model.applied_scale();
            let result = file
                .scene
                .meshes
                .get(mesh)
                .map(|mesh| {
                    mesh.primitives
                        .iter()
                        .map(|p| {
                            let data = gltf_primitives(core::slice::from_ref(p), scale);
                            let mut attributes = Vec::with_capacity(data.positions.len());
                            encode_attributes(&data.as_data(), &mut attributes);
                            (data, attributes)
                        })
                        .collect()
                })
                .ok_or_else(|| String::from("the file has no such mesh"));
            Done::Primitives {
                asset,
                generation,
                result,
            }
        }
        Job::Skin {
            asset,
            split,
            file,
            mesh,
            generation,
        } => {
            engine_profiler::zone!("assets::load::skin");
            let result = crate::skins::build(&file, mesh, split).and_then(|built| {
                built
                    .map(|(parts, rig)| (parts, Arc::new(rig)))
                    .ok_or_else(|| String::from("no node draws the mesh with a skin"))
            });
            Done::Skin {
                asset,
                split,
                generation,
                result,
            }
        }
        Job::Image {
            key,
            path,
            cache,
            generation,
        } => {
            engine_profiler::zone!("assets::load::image");
            // A built game's image left out of its folder: its texture by the pack's record.
            if let Some(texture) = cache
                .as_deref()
                .and_then(|cache| cache.packed_texture(&path, key.usage()))
            {
                return Done::Texture {
                    key,
                    generation,
                    result: Ok(Made::Cached(texture)),
                };
            }
            let result = std::fs::read(&path)
                .map_err(|e| format!("{}: {e}", path.display()))
                .and_then(|bytes| {
                    // The image's own settings (E4-9): one kept uncompressed skips the cache.
                    let settings = AssetMeta::read(&path);
                    let cache = cache.filter(|_| {
                        settings.texture.compression != TextureCompression::Uncompressed
                    });
                    if let Some(texture) = cache
                        .as_deref()
                        .and_then(|cache| cached_texture(cache, &bytes, key.usage()))
                    {
                        return Ok(Made::Cached(texture));
                    }
                    let image = decode_image(&bytes).map_err(|e| e.to_string())?;
                    let compress = cache.map(|_| Source {
                        texture: TextureSource::Uri(
                            path.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default(),
                        ),
                        dir: path.parent().map(Path::to_path_buf).unwrap_or_default(),
                    });
                    Ok(Made::Decoded {
                        image: build_mips(&image, key.usage()),
                        compress,
                    })
                });
            Done::Texture {
                key,
                generation,
                result,
            }
        }
        Job::Texture {
            key,
            file,
            cache,
            generation,
        } => {
            engine_profiler::zone!("assets::load::texture");
            let result = file
                .scene
                .textures
                .get(key.texture)
                .ok_or_else(|| String::from("the file has no such texture"))
                .and_then(|texture| {
                    // A built game's image left out of its folder (ADR 0126's G3b).
                    if let TextureSource::Uri(uri) = &texture.source
                        && let Some(texture) = cache
                            .as_deref()
                            .and_then(|c| c.packed_texture(&file.dir.join(uri), key.usage()))
                    {
                        return Ok(Made::Cached(texture));
                    }
                    let bytes = read_texture(&texture.source, Some(&file.dir))
                        .map_err(|e| e.to_string())?;
                    // An image file's own settings, or its model's for one inside it (E4-9):
                    // one kept uncompressed skips the cache.
                    let settings = match &texture.source {
                        TextureSource::Uri(uri) => AssetMeta::read(&file.dir.join(uri)).texture,
                        TextureSource::Embedded { .. } => file.meta.texture,
                    };
                    let cache =
                        cache.filter(|_| settings.compression != TextureCompression::Uncompressed);
                    if let Some(texture) = cache
                        .as_deref()
                        .and_then(|cache| cached_texture(cache, &bytes, key.usage()))
                    {
                        return Ok(Made::Cached(texture));
                    }
                    let image = decode_image(&bytes).map_err(|e| e.to_string())?;
                    let compress = cache.map(|_| Source {
                        texture: match &texture.source {
                            TextureSource::Uri(uri) => TextureSource::Uri(uri.clone()),
                            // Its image read already: kept, without its file.
                            TextureSource::Embedded { mime, .. } => TextureSource::Embedded {
                                bytes,
                                mime: mime.clone(),
                            },
                        },
                        dir: file.dir.clone(),
                    });
                    Ok(Made::Decoded {
                        image: build_mips(&image, key.usage()),
                        compress,
                    })
                });
            Done::Texture {
                key,
                generation,
                result,
            }
        }
        Job::Compress {
            key,
            source,
            cache,
            generation,
        } => {
            engine_profiler::zone!("assets::load::compress");
            // A texture compressed meanwhile (the same image in another file, or by
            // another run) is the cache's.
            let result = texture_bytes(&source).and_then(|bytes| {
                import_texture(&bytes, key.usage(), Some(&cache), pool)
                    .map(|(texture, _)| texture)
                    .map_err(|e| e.to_string())
            });
            Done::Compressed {
                key,
                generation,
                result,
            }
        }
        Job::Colliders {
            file,
            gltf,
            cache,
            generation,
        } => {
            engine_profiler::zone!("assets::load::colliders");
            Done::Colliders {
                file,
                generation,
                result: cook_model_colliders(&gltf, cache.as_deref()),
            }
        }
    }
}

/// A thread's priority on Windows.
#[derive(Clone, Copy)]
enum Priority {
    BelowNormal,
    Lowest,
}

fn set_priority(priority: Priority) {
    #[cfg(windows)]
    {
        use engine_platform::thread::{ThreadPriority, set_current_thread_priority};
        let _ = set_current_thread_priority(match priority {
            Priority::BelowNormal => ThreadPriority::BelowNormal,
            Priority::Lowest => ThreadPriority::Lowest,
        });
    }
    #[cfg(not(windows))]
    let _ = priority;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn loader_shutdown_skips_work_waiting_on_the_worker_pool() {
        let (tx, rx) = mpsc::channel();
        let stopping = AtomicBool::new(false);
        let file = AssetId::new();
        let job = || Job::Import {
            file,
            path: "missing.gltf".into(),
            generation: 1,
        };
        let root = std::env::temp_dir().join(format!("ofelia-missing-{file}"));
        run_if_live(&stopping, job(), &root, None, &tx);
        assert!(matches!(
            rx.try_recv(),
            Ok(Done::Imported { result: Err(_), .. })
        ));
        stopping.store(true, Ordering::Release);
        run_if_live(&stopping, job(), &root, None, &tx);
        assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    }

    #[test]
    fn reload_drops_only_unsent_work_for_that_file() {
        let mut loader = Loader::new_with_bg_jobs(PathBuf::new(), BackgroundJobs::default());
        let [a, b, c] = [AssetId::new(), AssetId::new(), AssetId::new()];
        // Model a full worker queue deterministically. Two results are still
        // outstanding, one for the invalidated file and one for another file.
        for file in [a, b, a, c, a] {
            loader.loading.backlog.push_back(Job::Import {
                file,
                path: "model.gltf".into(),
                generation: 0,
            });
        }
        loader.loading.in_flight = 7;
        loader.discard_pending(a);
        loader.discard_pending(a);
        assert_eq!(loader.loading.in_flight, 4);
        let mut jobs = loader.loading.backlog.iter();
        assert!(matches!(jobs.next(),Some(Job::Import{file,..}) if *file==b));
        assert!(matches!(jobs.next(),Some(Job::Import{file,..}) if *file==c));
        assert!(jobs.next().is_none());
        loader.discard_pending(b);
        loader.discard_pending(c);
        assert!(loader.busy());
        assert_eq!(loader.loading.in_flight, 2);
        assert!(loader.loading.backlog.is_empty());
    }

    #[test]
    fn background_jobs_shares_one_bounded_pool_without_deadlock_or_starvation() {
        let bg = BackgroundJobs::default();
        let p1 = bg.pool().unwrap();
        let p2 = bg.clone().pool().unwrap();
        assert!(Arc::ptr_eq(&p1, &p2));
        let workers = p1.num_workers();
        assert!(
            (1..=4).contains(&workers),
            "expected default background pool within 1..=4, got {workers}"
        );

        // Simulate 4 concurrent background subsystems (compression with nested parallel_for,
        // collider cooking, navmesh baking, and general CPU decode) hitting the single pool
        // simultaneously from separate external threads -> zero deadlock, zero starvation.
        let completed = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for lane in 0..4usize {
            let pool = Arc::clone(&p1);
            let done = Arc::clone(&completed);
            handles.push(std::thread::spawn(move || {
                for _ in 0..8 {
                    let pool_ref = pool.as_ref();
                    let done_ref = done.as_ref();
                    pool_ref.scope(|s| {
                        for _ in 0..2 {
                            s.spawn(move || {
                                if lane == 0 {
                                    // Nested parallel_for inside worker (texture BC7 path).
                                    pool_ref.parallel_for(16, 4, |_, range| {
                                        done_ref.fetch_add(range.len(), Ordering::Relaxed);
                                    });
                                } else {
                                    done_ref.fetch_add(1, Ordering::Relaxed);
                                }
                            });
                        }
                    });
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // lane 0: 8 * 2 * 16 = 256; lanes 1..3: 3 * 8 * 2 = 48 -> total 304.
        assert_eq!(completed.load(Ordering::Acquire), 304);
    }
}
