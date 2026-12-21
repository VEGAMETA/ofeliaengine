# 0002. Job system

- Status: Accepted (ref-1 numbers below, Bench workflow run 36195882582).
- Date: 2026-09-25
- Research: [docs/research/job-system.md](../research/job-system.md)

## Context

CLAUDE.md §5 requires our own job system, compared against rayon, bevy_tasks, enkiTS and
Naughty Dog's fibers, with zero heap allocations per frame, no locks on hot paths and
P/E-core aware placement. The engine needs fork-join over borrowed data (`join`, scoped
spawns), deterministic data-parallel loops (physics, §8), participation of the main and
render threads, and low wake-up latency at frame start.

## Options

1. **rayon as is.** Mature, fast `join`. But every `scope.spawn` allocates (measured
   below), crossbeam's deque grows and shrinks its buffer under bursty load, idle workers
   sleep on a `Mutex` + `Condvar`, parallel-iterator splitting depends on timing, and
   non-worker threads cannot participate (they block in `install`).
2. **bevy_tasks.** Built on `async-executor`: one heap allocation per task, results
   collected into a `Vec`, an async runtime in the core (§5 forbids it).
3. **enkiTS through FFI.** Good game-oriented design (fixed pipes, pinned tasks,
   priorities, external threads). But it is C++: a C callback per task, no borrow checking
   across the boundary, a C++ build in the core crate.
4. **Fibers (Naughty Dog style)** on the Windows fiber API. Waiting would never nest stacks
   or run unrelated work on top of a waiter. But in Rust a fiber that resumes on another
   thread invalidates thread-local addresses the compiler may have cached, `MutexGuard`s
   and `RefCell` borrows can be held across a switch, unwinding across fiber boundaries
   is unsupported, and debuggers and Tracy need extra fiber support. The stacks cost
   ~24 MiB for Naughty Dog's configuration.
5. **Heartbeat scheduling (chili).** Excellent for fine-grained recursive `join`, but it
   offers nothing else and needs a timer thread that wakes periodically.
6. **Our own work-stealing pool** (chosen), combining the best-fitting ideas from the
   research.

## Design of option 6

- **Deques:** fixed-capacity Chase–Lev (C11 orderings from Lê et al. 2013), `AtomicPtr`
  slots, default 1024 per participant. A push into a full deque runs the job inline.
  Verified with loom model checks (`RUSTFLAGS="--cfg loom"`); a mutation test (removing
  the `SeqCst` fence in `pop`) is caught by the models.
- **Injector:** Vyukov bounded MPMC queue for non-participant threads.
- **Jobs without allocation:** `join` and `parallel_for` keep their records on the
  caller's stack; `Scope::spawn` bump-allocates records in a per-participant arena (64 KiB
  default) that is rewound when the scope ends — scopes nest strictly per thread, so the
  arena behaves like a stack. Arena full → the job runs inline.
- **`parallel_for(len, grain, f)`:** chunk `i` is always `i*grain .. min((i+1)*grain, len)`.
  One record on the caller's stack; threads claim chunks from an atomic counter; up to
  (participants − 1) references to the same record are published for thieves. Per-chunk
  results combined in chunk order are deterministic regardless of thread count.
- **Sleeping:** `std::thread::park` (`WaitOnAddress` on Windows, futex on Linux), a
  per-participant state (`AWAKE/SLEEPING/WOKEN/WOKEN_SEARCH`) claimed by CAS, and a
  sleeping bitmask as a hint. No mutex or condition variable anywhere. Wake-ups are
  throttled Go-style: a single push wakes one sleeper only if nobody is searching; a
  searcher that finds work hands the search over; `parallel_for` wakes as many sleepers
  as it published references. Local pushes skip the `SeqCst` fence (a missed wake-up only
  costs parallelism, since the owner runs its own jobs while waiting); injected jobs and
  latch completions keep it (a missed wake-up there would hang).
- **Participants:** N workers plus E external slots (default 2). The main and render
  threads call `register_current_thread` and then run jobs while they wait.
- **Panics:** caught per job and re-thrown on the waiting thread after all jobs of the
  operation have finished; the pool stays usable.
- **Placement:** `on_thread_start(index)` hook; `engine_platform` will use it for CPU
  sets, P-cores and thread priority.
- **Background work:** a second `ThreadPool` with low OS priority rather than priority
  levels inside one pool, so the OS preempts long jobs when frame workers need a core.

## Measurements

`cargo bench -p engine_core --bench jobs` (harness in `crates/engine_core/benches/jobs.rs`):
engine and rayon measured in alternating blocks, rayon operations run inside
`rayon.install` (on a rayon worker) as ours run on a registered participant. Heap
allocations counted by a global counting allocator.

### Container (not reference hardware)

4 vCPU cloud container, Linux, `bench` profile, commit of this ADR; three runs.
Ratio = rayon median / engine median (> 1: engine faster).

| Case | Engine median (run 1) | Ratio, 3 runs | Allocations per op, engine / rayon |
|---|---|---|---|
| `join`: fib(30), sequential below 12 | 795 µs | 1.04 / 1.01 / 1.04 | 0 / 0 |
| `parallel_for`: 1M items, 256 even chunks | 664 µs | 1.06 / 1.04 / 1.04 | 0 / 0 |
| `parallel_for`: 256 chunks, triangular cost | 520 µs | 1.09 / 1.07 / 1.13 | 0 / 0 |
| `scope`: 256 spawns of ~50 ns | 64 µs | 1.16 / 1.02 / 1.01 | **0 / 256** |
| Cold burst after 3 ms idle | 48 µs | 1.31 / 1.03 / 1.01 | 0 / 0 |

Absolute times in the container vary by up to 2× between runs; the interleaved ratios
are stable to a few percent.

### ref-1 (reference machine)

Ryzen 7 7700, 16 threads, Windows 11 24H2 (`docs/perf/reference-hw.md`), `bench` profile,
commit `ff35272`, Bench workflow run 36195882582. Engine: 15 workers + registered caller;
rayon: 16 threads.

| Case | Engine median / p90 | rayon median / p90 | rayon / engine | Allocations per op, engine / rayon | Sequential |
|---|---|---|---|---|---|
| `join`: fib(30), sequential below 12 | 179.6 / 228.3 µs | 184.0 / 213.5 µs | 1.02x | 0 / 0 | 1543 µs |
| `parallel_for`: 1M items, 256 even chunks | 147.5 / 162.5 µs | 171.3 / 212.8 µs | 1.16x | 0 / 0 | 1251 µs |
| `parallel_for`: 256 chunks, triangular cost | 91.6 / 112.7 µs | 100.7 / 120.7 µs | 1.10x | 0 / 0 | 1264 µs |
| `scope`: 256 spawns of ~50 ns | 41.6 / 44.1 µs | 54.5 / 61.4 µs | 1.31x | **0 / 256** | – |
| Cold burst after 3 ms idle | 19.3 / 35.4 µs | 41.1 / 71.1 µs | **2.13x** | 0 / 0 | – |

A second ref-1 run (commit `27f736d`, run 36196015262) gave ratios 1.01 / 1.14 / 1.04 /
1.50 / 1.94 in the same order. In both runs our `join` p90 was worse than rayon's
(228 vs 214 µs, 231 vs 188 µs) while the medians matched; see Consequences.

The engine matches rayon on fine-grained `join` and is faster everywhere else, most
visibly when waking an idle pool (the frame-start case) and when spawning many small
jobs, while allocating nothing. ref-1 is not a dedicated benchmark machine; one run.

### Zero allocations

`crates/engine_core/tests/jobs_zero_alloc.rs`: after warm-up, 500 "frames" of
`join` (fib 18), a scope with 256 spawns and a 64-chunk `parallel_for` perform **0**
heap allocations process-wide.

## Decision

Option 6: our own pool in `engine_core::jobs`, as designed above. rayon stays a
dev-dependency as the benchmark baseline only.

## Consequences

- Every engine subsystem uses `engine_core::jobs::ThreadPool`; no other thread pools in
  the runtime.
- Limits: at most 64 participants per pool; `Scope::spawn` only from the thread that owns
  the scope (nested parallelism opens a nested scope or uses `join`); job records larger
  than the arena run inline.
- Help-while-waiting can run an unrelated long job on top of a waiter and delay it. Frame
  work must therefore stay fine-grained, and long work goes to the background pool.
- Not implemented yet, to add when a subsystem needs them: task-graph dependencies (the
  render graph and ECS scheduler will drive this), pinned tasks, Tracy zones per job
  (with the Tracy integration), CPU-set placement (with `engine_platform`).
- Investigate the `join` p90 tail on ref-1 (worse than rayon in two runs while the medians
  match): likely candidates are wake-up throttling during deep recursion and victim
  selection; measure with Tracy zones before changing anything.
- To revisit with numbers: spin duration before parking (`spin_rounds`, default 64),
  deque capacity, heartbeat-style lazy splitting for fine-grained `join`, fibers if
  waiting latency becomes a measured problem.

## Addendum (2026-10-11): foreign jobs

A C library's task callbacks hand jobs to the pool from whichever thread they run on: Jolt
queues the jobs that waited for a finished one from the worker that finished it. `Scope`
takes spawns from its owner thread only (it is not `Sync`), so `ForeignJobs` gives such
code its own path:

- a fixed set of job records, made once (2,048 for Jolt: its most jobs in flight), each a
  `JobHeader` and the job's function and argument (`unsafe extern "C" fn(*mut c_void)`);
- the free records in a lock-free stack (Treiber's, its head a 32-bit index and a 32-bit
  tag counting changes, against ABA; a loom model checks two threads popping and pushing);
- `submit` pops a record, fills it and pushes it into the pool's injector (the release and
  acquire of the injector order the record's contents); with no record free or the
  injector full it refuses, and the caller runs the job at once (every overflow of the
  pool degrades so);
- the executing worker runs the job, gives the record back, then counts it done; `wait`
  returns once every submitted job is done (a thread of the pool runs jobs meanwhile,
  another hands the wait to the pool through `install`).

No allocation per job; the records are released before `wait` returns, so they can be
dropped right after. First user: Jolt Physics (review 2 §3.10, `JoltBackend::set_jobs`).
Box2D v3's task callbacks can use it the same way.

**Fixed the same night:** the count of jobs was a plain counter, so a waiter that went to
sleep in the pool (no job left for it while the last ones still ran elsewhere) was never
woken when they finished; a full check caught `jobs_from_many_threads_all_run_once`
hanging. The count now shares one atomic word with the waiting participant's index: the
job that finishes last reads whom to wake from its own decrement and touches nothing
after it (as the pool's `CountLatch` does). One waiter registers at a time; another waits
without sleeping (`Registry::work_until`). Tests: `waiting_never_misses_the_last_job`
(400 batches of jobs long enough for the waiter to fall asleep: hung within seconds
before the fix) and `two_waiters_at_once`.

## Addendum (2026-12-17): MT-2 foreground pool sizing, main-thread registration & placement

Staged ABBA measurements on `ref-1` (Ryzen 7 7700 8C/16T, 1 LLC; RTX 4060 Ti & Radeon 2-CU;
[docs/research/mt-2-pool-placement.md](../research/mt-2-pool-placement.md)) established:

1. **Main-thread registration (`Player::jobs`).** Registering the frame thread as an external
   participant in `Player::jobs` (with an RAII guard calling `unregister_current_thread` on
   drop or early init failure, and `IS_WORKER` / slot-reuse guards in `engine_core::jobs`)
   cut CPU frame p50 by **21.2%** (RTX) / **16.6%** (Radeon) in `sponza`, **12.5% / 12.1%**
   in `stress20k`, and **4.5% / 3.4%** in `mixed`, cutting `animation (jobs) + poses` by
   23–43% across all scenarios with zero allocations and bit-exact determinism.
2. **Physical-core sizing for the foreground pool (`P − 1`).** Sizing `Player::jobs` to
   `avail_physical - 1` (clamped to `1..=(MAX_PARTICIPANTS - 2)`) from
   `CpuTopology::available_for_process()` instead of `L − 1` further cut `stress20k` CPU
   frame p50 by **5.1% / 3.1%** and p99 by **9.0% / 12.8%** (RTX / Radeon), reduced Radeon
   `light` p99 by **18.5%**, lowered WASAPI audio render p99/max on `sponza`/`mixed`/Radeon
   `stress20k`, and removed 8 steady-state OS threads on 8C/16T while staying at parity on
   `sponza`, `mixed`, and `mixed-bg`. Offline/cooker pools (`ThreadPool::builder().build()`)
   retain their `L − 1` default.
3. **Soft CPU Sets (`SetThreadSelectedCpuSets`) — negative result on homogeneous CPUs.**
   Restricting foreground threads to one primary logical CPU per physical core (`primary`,
   `all-primary`) regressed RTX `stress20k` by +2.3–4.4% and raised WASAPI audio render
   p99/max on RTX `mixed-bg` and Radeon `stress20k`; adding 8 SMT-overflow workers
   (`smt-second`) regressed RTX `stress20k` p95/p99 by 9–11%. `Player::jobs` therefore keeps
   Windows' default SMT-aware scheduling. Topology-agnostic primitives
   (`available_for_process`, `primary_logical_per_core_ids`, `groups`, `numa_nodes`) live in
   `engine_platform::cpu` for MT-4 / MT-10 / MT-11; hybrid P/E and multi-CCD CPUs remain
   unverified on hardware.

External participants occupy fixed slots for the lifetime of a pool. An unregistered
thread can return to its own slot. Checking the stored thread ID at registration
prevents an OS-recycled TLS address from claiming a slot with an obsolete wake
handle. Exhaustion returns `RegisterError`. Ordinary callers can still use `install`.
