//! Steady-state parallel navigation batch queries allocate nothing on the Rust heap (MT-5),
//! both at full concurrency and when the query pool has fewer contexts than worker threads.

#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_core::jobs::ThreadPool;
use engine_core::math::Vec3;
use engine_nav::{
    BakeSettings, NavMesh, NavQueryPool, PathBatchOut, PathRequest, PathStatus, bake,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

struct CountingAllocator;

static COUNTING: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

// SAFETY: forwards all calls directly to `System`.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: upholds GlobalAlloc contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: upholds GlobalAlloc contract.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        if COUNTING.load(Ordering::Relaxed) {
            ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: upholds GlobalAlloc contract.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn steady_state_parallel_batch_does_not_allocate() {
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
    let mesh = NavMesh::new(&data).unwrap();
    let shared = mesh.share();
    let jobs = ThreadPool::builder().workers(7).build().unwrap();
    jobs.register_current_thread().unwrap();

    let requests: Vec<PathRequest> = (0..128)
        .map(|i| {
            if i % 2 == 0 {
                PathRequest::new(Vec3::new(1.5, 0.0, 2.0), Vec3::new(1.5, 0.0, 10.0))
            } else {
                PathRequest::new(Vec3::new(1.5, 0.0, 10.0), Vec3::new(1.5, 0.0, 2.0))
            }
        })
        .collect();

    for cap in [8usize, 2usize] {
        let pool = NavQueryPool::new(shared.clone(), cap).unwrap();
        let mut out = PathBatchOut::new();
        // Warm up every context's reusable scratch buffers and `out`.
        for _ in 0..8 {
            pool.find_paths_batch(&jobs, &requests, &mut out);
        }
        ALLOCATIONS.store(0, Ordering::SeqCst);
        COUNTING.store(true, Ordering::SeqCst);
        for _ in 0..40 {
            pool.find_paths_batch(&jobs, &requests, &mut out);
            assert_eq!(out.len(), requests.len());
            assert_eq!(out.status(0), PathStatus::Complete);
        }
        COUNTING.store(false, Ordering::SeqCst);
        let allocs = ALLOCATIONS.load(Ordering::SeqCst);
        println!("NavQueryPool(cap={cap}, 7w+main, 40 × 128 paths): {allocs} Rust allocations");
        assert_eq!(
            allocs, 0,
            "steady-state find_paths_batch allocated with cap={cap}"
        );
    }

    jobs.unregister_current_thread();
}
