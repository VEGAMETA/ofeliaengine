# MT-12: Non-Temporal Stores and CPU Cache Pressure

- Date: 2026-12-26
- Base commit: `921db82f` (post-E14 `main`)
- Reference hardware: `ref-1` (`docs/perf/reference-hw.md`) — AMD Ryzen 7 7700 (Zen 4, 8C/16T, 1 MiB L2/core, 32 MiB shared L3, 3,072-entry L2 DTLB, 64 GiB DDR5-6000), NVIDIA GeForce RTX 4060 Ti (16 GiB ReBAR, driver 617.42), AMD Radeon RDNA2 2-CU iGPU (UMA, driver 26.8.1), USB WASAPI (48 kHz, 10 ms period), Windows 11 x64 (`VCRUNTIME140.dll`, MSVC 14.51), Rust stable 1.94.1 (`x86-64-v2` baseline, runtime AVX2/AVX-512F dispatch).
- Benchmarks added/extended:
  - `crates/engine_render/examples/nt_store_bench.rs` (16 KiB–64 MiB throughput, `sfence` cost, immediate read-back penalty, L2/L3 cache pollution, GPU `vkCmdCopyBuffer`, and `PlaneUpload::stage` video staging).
  - `crates/engine_app/examples/mt_bench.rs` (`--upload-stress <none|wc-memcpy|wc-avx2-nt|wb-memcpy|wb-avx2-nt>`, `--upload-mib`, `--upload-chunk-kib` for in-engine frame p99 and live WASAPI audio stability).
- Decision: **Do not add manual SSE2/AVX2 non-temporal store intrinsics to runtime copy paths.** Keep Vulkan Write-Combined (`MemoryLocation::Upload` / `Dynamic`) mappings for write-once CPU-to-GPU bulk uploads and `MemoryLocation::Streaming` (WB `HOST_CACHED`) with ordinary copies/decompression for CPU-read-back paths (ADR 0057).

---

## 1. Research: Hardware Architecture & Open-Source Reference Implementations

Checked 2026-12-26. No third-party code was carried over; GPL/LGPL sources (glibc, FFmpeg) were consulted for design ideas and thresholds only.

| Source | License | Key mechanism / findings |
|---|---|---|
| **AMD Software Optimization Guide for AMD Family 19h Models 10h–1Fh (Zen 4, doc 56665)** | Vendor documentation | Zen 4 has 1 MiB private L2/core, 32 MiB shared victim L3, Write-Combining Buffers (WCBs) shared by PAT Write-Combined (WC) mappings and `MOVNTDQ`/`VMOVNTDQ`/`VMOVNTDQA` streaming stores. Non-temporal stores bypass L1/L2/L3 and avoid Read-For-Ownership (RFO), cutting DRAM traffic from 2× (read+write) to 1× (write-only) on Write-Back (WB) pages, but require `SFENCE` to guarantee global visibility before GPU/DMA submission and degrade performance severely if the CPU reads the destination back. On PAT WC pages, **ordinary stores already bypass cache and route through WCBs**. |
| **Vulkan Memory Allocator (VMA, GPUOpen, checked v3.x)** | MIT | Separates `HOST_ACCESS_SEQUENTIAL_WRITE` (preferring WC `HOST_VISIBLE | HOST_COHERENT` without `HOST_CACHED`, or ReBAR `DEVICE_LOCAL | HOST_VISIBLE`) from `HOST_ACCESS_RANDOM` (`HOST_CACHED` WB). Relies on page-attribute WC + standard `memcpy` for sequential staging uploads; warns against CPU read-back from WC pages. |
| **Granite (Themaister, Vulkan engine)** | MIT | Uses persistently mapped `HOST_VISIBLE | HOST_COHERENT` (WC) ring/staging buffers for per-frame uniform/buffer/texture uploads with ordinary sequential writes (`memcpy`); keeps `HOST_CACHED` for readback buffers. Does not maintain custom x86 NT-store wrappers for WC uploads. |
| **Wicked Engine (Turanszkij)** | MIT | Uses sequential staging uploads into write-combined upload heaps via `std::memcpy`; focuses optimization on avoiding extra CPU copies and staging directly into mapped GPU buffers rather than custom NT intrinsics. |
| **glibc `memmove-vec-unaligned-erms.S` (x86-64)** | LGPL-2.1 (ideas only) | Switches to non-temporal `VMOVNT` stores only on very large copies exceeding `__x86_shared_non_temporal_threshold` (default `3/4 * L3` per core/package, tuned up to several MiB) because below cache capacity temporal stores are faster and preserve reuse. |
| **FFmpeg `libswscale` / `libavutil`** | LGPL-2.1 (ideas only) | Uses `movntq`/`movntdq` selectively in planar-to-packed pixel conversions targeting cached system RAM when frames exceed cache working sets; avoids NT stores on small tiles or when outputs feed immediately into another CPU filter. |
| **Windows 11 `C:\Windows\System32\vcruntime140.dll` (`memcpy`, MSVC 14.51)** | OS runtime (inspected via `dumpbin /disasm` on `ref-1`, 2026-12-26) | Every Rust `copy_from_slice` / `copy_nonoverlapping` on `x86_64-pc-windows-msvc` imports `memcpy` from `VCRUNTIME140.dll`. Direct disassembly of `0x18001DC50..0x18001DF40` on `ref-1` shows three size tiers: (1) `len <= 8 KiB` (`0x2000`): AVX2 temporal `vmovdqu`+`vmovdqa`; (2) `8 KiB < len <= 1.5 MiB` (`0x180000`): ERMS `rep movsb` (cached on WB, WC on WC); (3) **`len > 1.5 MiB` (`cmp r8, 180000h; ja 18001DE10`)**: **256-byte unrolled AVX2 `vmovdqu` + `vmovntdq` non-temporal streaming stores followed by `sfence` + `vzeroupper`**, with no software `prefetchnta`. |

### Critical Platform Discovery (`VCRUNTIME140.dll`) & Scope Boundaries

Because Rust on `x86_64-pc-windows-msvc` dynamically imports `VCRUNTIME140.dll!memcpy` (verified on `ref-1` with MSVC CRT 14.51):
- Contiguous copies **larger than 1.5 MiB** (`1,572,864 B`) already execute AVX2 non-temporal stores (`vmovntdq`) + `sfence` automatically in this CRT build.
- **Applicability boundary:** this exact `1.5 MiB` cutoff and instruction sequence are specific to Windows 11 x64 dynamic `VCRUNTIME140.dll` (MSVC 14.51) observed on our Zen 4 host (`ref-1`). Static CRT links (`+crt-static`), future/older CRT revisions, or CPUs without ERMS/AVX2 may select different thresholds or loops.
- The **only** region where custom NT-store intrinsics differ behaviorally from `VCRUNTIME140.dll!memcpy` on `ref-1` is:
  1. Write-Back (`HOST_CACHED` / process RAM) copies in the **`<= 1.5 MiB`** band (where this CRT uses cached ERMS `rep movsb`), or
  2. Non-contiguous / transforming loops (such as row-strided `PlaneUpload::stage` chroma interleaving) that do not call `memcpy` with a `> 1.5 MiB` length.
- On **Write-Combined (WC)** Vulkan memory (`Upload` and `Dynamic`), the CPU page attribute (PAT) routes stores through Write-Combining Buffers and bypasses L1/L2/L3 regardless of whether `rep movsb`, `vmovdqa`, or `vmovntdq` is executed. Actual WC/WB memory-type selection and PCIe/UMA behavior depend on the Vulkan driver and hardware topology; the measurements below cover only `ref-1` (Ryzen 7 7700 Zen 4, RTX 4060 Ti 617.42, Radeon 2-CU 26.8.1).

---

## 2. Engine Copy-Path Audit

Every bulk CPU-to-GPU and asset-decode copy site in the engine was audited against `crates/engine_rhi/src/memory/mod.rs:128-145`.

### Selected Vulkan Memory Types on `ref-1`

| `MemoryLocation` | RTX 4060 Ti (type / flags / heap) | Radeon 2-CU (type / flags / heap) | CPU Caching |
|---|---|---|---|
| `Upload` | Type 2: `HOST_VISIBLE \| HOST_COHERENT` (heap 1, 31.5 GiB) | Type 1: `HOST_VISIBLE \| HOST_COHERENT` (heap 0, 15.8 GiB) | **WC (uncached, write-combining)** |
| `Dynamic` | Type 4: `DEVICE_LOCAL \| HOST_VISIBLE \| HOST_COHERENT` (heap 0, 15.7 GiB ReBAR) | Type 2: `DEVICE_LOCAL \| HOST_VISIBLE \| HOST_COHERENT` (heap 1, 31.6 GiB UMA) | **WC (uncached, write-combining)** |
| `Streaming` | Type 3: `HOST_VISIBLE \| HOST_COHERENT \| HOST_CACHED` (heap 1, 31.5 GiB) | Type 3: `HOST_VISIBLE \| HOST_COHERENT \| HOST_CACHED` (heap 0, 15.8 GiB) | **WB (cached)** |
| `Readback` | Type 3: `HOST_VISIBLE \| HOST_COHERENT \| HOST_CACHED` (heap 1, 31.5 GiB) | Type 3: `HOST_VISIBLE \| HOST_COHERENT \| HOST_CACHED` (heap 0, 15.8 GiB) | **WB (cached)** |

### Audited Bulk Copy Sites

| Subsystem & File | Memory Location | Copy Pattern | CPU Read-Back? | NT-Store Candidate? |
|---|---|---|---|---|
| `TexturePool::prepare_batch` (`Source::Owned`), `crates/engine_render/src/texture_pool.rs:1200-1221` | `Upload` (**WC**) | Sequential `copy_from_slice` per mip level | No | **No** — already WC; `memcpy` saturates DDR5 & switches to `vmovntdq` > 1.5 MiB |
| `TexturePool::staging` ring, `crates/engine_render/src/texture_pool.rs:893` | `Streaming` (**WB**) | IoRing DMA (raw) or `zstd` decompression in place | **Yes** (`zstd` match history) | **Forbidden (ADR 0057)** — uncached/NT output slows `zstd` by 25–40× |
| `GeometryPool::record_uploads`, `crates/engine_render/src/mesh.rs:1685-1706` | `Upload` (**WC**) | 3× sequential `copy_from_slice` (positions, attributes, indices) | No | **No** — already WC |
| `decode_mesh_level`, `crates/engine_streaming/src/lib.rs:271-304` | Process RAM `AlignedBuffer` (**WB**) | Streaming worker encodes vertices/indices/meshlets | **Yes** (frame thread immediately copies into `staged_*` `Vec`s) | **No** — immediate CPU read-back is 2.3–7.5× slower with NT stores |
| `UploadRing` / `GpuScene`, `crates/engine_render/src/upload.rs:89-191`, `gpu_scene.rs:760-776` | `Dynamic` (**WC**) | Per-frame transforms, slot words, uniforms, lines | No | **No** — already WC; small writes would pay `sfence` penalty |
| `PlaneUpload::stage` (software `rav1d` video), `crates/engine_video/src/convert.rs:399-489` | `Upload` (**WC**) | Row-by-row luma `copy_from_slice` + Cb/Cr byte/u16 interleave (3.11 MiB @ 1080p8, 24.88 MiB @ 4K10) | No | **Benchmarked explicitly below** — already WC; scalar LLVM code matches AVX2 NT within 0.1–2.1% |
| `MaterialPool`, `crates/engine_render/src/material.rs:839` | `Upload` (**WC**) | Small sparse material parameter uploads | No | **No** — small, WC |

---

## 3. Microbenchmark Results (`nt_store_bench`, 16 KiB–64 MiB)

All runs on `ref-1`, `--release` (Rust 1.94.1, stable), `VK_LOADER_LAYERS_DISABLE=~implicit~`. Median of 9 trials (~128 MiB/trial); NT variants include `_mm_sfence()`.

### 3.1 Copy Throughput (GB/s) — RTX 4060 Ti

#### `Upload` (WC host staging)

| Size | `memcpy` | `avx2_temporal` | `sse2_nt` | `avx2_nt` | `avx2_nt_nta` | `avx512_nt` |
|---|---:|---:|---:|---:|---:|---:|
| 16 KiB | **30.79** | 31.57 | 27.45 | 27.92 | 27.90 | 27.78 |
| 64 KiB | **31.85** | 31.75 | 30.70 | 30.77 | 30.71 | 30.79 |
| 256 KiB | **31.78** | 31.84 | 31.53 | 31.57 | 31.52 | 31.57 |
| 1 MiB | 31.62 | 31.73 | 31.70 | 31.71 | 31.65 | 31.75 |
| 2 MiB | 31.66 | 31.81 | 31.74 | 31.65 | 31.69 | 31.71 |
| 4 MiB | 31.70 | 31.77 | 31.78 | 31.75 | 31.72 | 31.70 |
| 16 MiB | 31.48 | 31.78 | 31.50 | 31.51 | 30.99 | 30.79 |
| 32 MiB | 30.27 | 28.28 | 27.59 | 29.56 | 30.14 | 28.40 |
| 64 MiB | 29.09 | 28.07 | 28.06 | 29.52 | 30.11 | 29.85 |

#### `Streaming` (`HOST_CACHED` WB)

| Size | `memcpy` | `avx2_temporal` | `sse2_nt` | `avx2_nt` | `avx2_nt_nta` | `avx512_nt` |
|---|---:|---:|---:|---:|---:|---:|
| 16 KiB | **148.34** | 84.80 | 27.89 | 27.81 | 27.78 | 27.82 |
| 64 KiB | **82.95** | 83.74 | 30.78 | 30.72 | 30.73 | 30.76 |
| 256 KiB | **82.96** | 83.52 | 31.47 | 31.33 | 31.46 | 31.43 |
| 1 MiB | **70.27** | 62.78 | 31.42 | 31.54 | 31.35 | 31.05 |
| 2 MiB | 31.12 | **62.74** | 30.94 | 31.23 | 29.61 | 30.49 |
| 4 MiB | 30.54 | **61.40** | 30.05 | 30.86 | 30.32 | 30.32 |
| 16 MiB | 30.05 | 31.18 | 30.02 | 29.96 | 29.70 | 29.35 |
| 32 MiB | 27.07 | 19.95 | 26.66 | 28.33 | 29.51 | 29.16 |
| 64 MiB | 28.77 | 20.15 | 26.38 | 29.58 | 29.82 | 29.72 |

#### `Dynamic` (PCIe 4.0 x8 ReBAR WC, VRAM-resident) — RTX 4060 Ti

At `16 KiB` (immediately after GPU residency copy) and `64 MiB` (sustained PCIe traffic), **all six copy kinds** hit the exact PCIe 4.0 x8 BAR ceiling of **11.34–11.37 GB/s** (`memcpy` 11.36 / 11.35, `avx2_temporal` 11.37 / 11.34, `sse2_nt` 11.36 / 11.34, `avx2_nt` 11.37 / 11.34, `avx512_nt` 11.36 / 11.35). Mid-sweep (`64 KiB–16 MiB` while GPU queues are completely idle), NVIDIA PCIe link power management steps the link down uniformly across instructions to Gen2 (**2.88 GB/s**) and Gen1 (**1.43 GB/s**, exact `7.88×` ratio vs Gen4), confirming BAR write rate is PCIe-link bound and insensitive to store instruction choice.

### 3.2 Copy Throughput (GB/s) — Radeon 2-CU (UMA)

#### `Upload` (WC host staging)

| Size | `memcpy` | `avx2_temporal` | `sse2_nt` | `avx2_nt` | `avx2_nt_nta` | `avx512_nt` |
|---|---:|---:|---:|---:|---:|---:|
| 16 KiB | **31.79** | 31.81 | 27.81 | 27.88 | 27.96 | 27.92 |
| 64 KiB | **31.82** | 31.75 | 30.60 | 30.76 | 30.78 | 30.72 |
| 256 KiB | **31.73** | 31.80 | 31.58 | 31.48 | 31.55 | 31.38 |
| 1 MiB | 31.51 | 31.69 | 31.56 | 31.67 | 31.73 | 31.71 |
| 2 MiB | 31.75 | 31.71 | 31.74 | 31.71 | 31.71 | 31.76 |
| 4 MiB | 31.44 | 31.79 | 31.75 | 31.75 | 31.64 | 31.70 |
| 16 MiB | 31.49 | 31.67 | 31.57 | 31.60 | 31.54 | 31.54 |
| 32 MiB | 29.87 | 28.66 | 28.57 | 29.97 | 30.67 | 30.44 |
| 64 MiB | 30.01 | 28.04 | 26.31 | 29.80 | 30.16 | 29.97 |

#### `Dynamic` (UMA `DEVICE_LOCAL | HOST_VISIBLE` WC) — Radeon 2-CU

Identical to `Upload (WC)`: `memcpy` **31.74 / 31.80 / 31.60 / 31.77 / 31.48 / 31.53 / 31.52 / 30.93 / 29.94 GB/s** (`16 KiB–64 MiB`), while `avx2_nt` is **27.93 / 30.68 / 31.53 / 31.75 / 31.72 / 31.74 / 31.65 / 30.22 / 29.62 GB/s** (slower at 16–64 KiB due to `sfence`, identical at 256 KiB–64 MiB).

#### `Streaming` (`HOST_CACHED` WB) — Radeon 2-CU

| Size | `memcpy` | `avx2_temporal` | `sse2_nt` | `avx2_nt` | `avx2_nt_nta` | `avx512_nt` |
|---|---:|---:|---:|---:|---:|---:|
| 16 KiB | **152.94** | 83.06 | 27.71 | 27.87 | 27.86 | 27.90 |
| 64 KiB | **83.31** | 84.41 | 30.74 | 30.70 | 30.69 | 30.66 |
| 256 KiB | **83.47** | 84.44 | 31.51 | 31.38 | 31.51 | 31.52 |
| 1 MiB | **72.03** | 71.13 | 31.57 | 31.73 | 31.72 | 31.73 |
| 2 MiB | 31.66 | **71.02** | 31.74 | 31.68 | 31.69 | 31.75 |
| 4 MiB | 31.60 | **70.67** | 31.71 | 31.64 | 31.77 | 31.75 |
| 16 MiB | 31.54 | 34.80 | 31.45 | 31.26 | 31.69 | 31.74 |
| 32 MiB | 30.66 | 26.92 | 29.09 | 30.86 | 30.73 | 30.61 |
| 64 MiB | 30.30 | 24.28 | 28.41 | 30.13 | 30.43 | 29.70 |

Notice the crisp step between `1 MiB` (**70.3–72.0 GB/s**) and `2 MiB` (**31.1–31.7 GB/s**) on `Streaming (WB)` (and identical on plain Process RAM): empirical confirmation of `VCRUNTIME140.dll`'s `1.5 MiB` (`0x180000`) `vmovntdq` threshold.

### 3.3 `_mm_sfence()` Cost, Immediate Read-Back Penalty, and GPU Transfer Integrity

- **Per-copy `_mm_sfence()` cost (Section 3):** **+0.064 to +0.116 µs/copy** on `16 KiB–256 KiB` across both `Upload (WC)` and `Streaming (WB)` on both GPUs. At `16 KiB` (`0.519 µs` copy time), `sfence` alone adds **+14.8%** overhead, directly causing the `31.8 -> 27.9 GB/s` regression.
- **Immediate CPU read-back after write on `Streaming` WB (Section 4):**
  - `16 KiB`: `memcpy` **0.17–0.18 µs** vs `avx2_nt` **1.25–1.30 µs** (**7.42–7.54× slower**).
  - `64 KiB`: **1.18–1.19 µs** vs **3.55–3.59 µs** (**3.00–3.02× slower**).
  - `256 KiB`: **4.69–4.71 µs** vs **12.83–13.28 µs** (**2.73–2.83× slower**).
  - `1 MiB`: **21.94–22.39 µs** vs **51.49–51.60 µs** (**2.30–2.35× slower**).
  - `2–16 MiB`: **0.98–1.01×** (because `VCRUNTIME140.dll` already switched to `vmovntdq` above `1.5 MiB`).
- **GPU `vkCmdCopyBuffer` throughput & byte-exact readback verification (64 MiB -> `Device`, Section 6):**
  - **RTX 4060 Ti:** `Upload` (`memcpy` 12.37 vs `avx2_nt` 11.95 GB/s), `Streaming` (`memcpy` 11.70 vs `avx2_nt` 12.03 GB/s) — all exact 64 MiB readback.
  - **Radeon 2-CU:** `Upload` (`memcpy` 19.07 vs `avx2_nt` 18.87 GB/s), `Streaming` (`memcpy` 18.02 vs `avx2_nt` 19.31 GB/s) — all exact 64 MiB readback.

### 3.4 L2 & L3 Hot Working-Set Cache Pollution (Section 5 — Indirect Measurement)

Pointer-chasing randomized cache-line rings (`512 KiB` L2 hot set, baseline **2.81–2.82 ns/line**; `8 MiB` L3 hot set fitting inside Zen 4's 3,072-entry L2 DTLB to reduce TLB noise, baseline **10.83–10.84 ns/line**).

**Methodology & PMU limitation:** Pointer chasing is an **indirect** cache-eviction proxy (sensitive to latency shifts of a hot working set after a copy), not a direct hardware cache-miss count. `wpr -pmcsources` confirms Zen 4 exposes `DcacheMisses`, `CacheMisses`, `DcacheAccesses`, `TotalCycles`, and `InstructionRetired`, but ETW PMC sampling requires elevated administrator privileges (`Admin=False` in this shell). **Hardware PMU L2/L3 miss counters therefore remain unverified**; conclusions on cache pressure rely on the indirect `ChaseRing` probe together with full in-engine frame-stage timings in §4.

| Hot set (baseline) | Memory | Copy size | RTX `memcpy` / `avx2_nt` / `avx2_nt_nta` (ns/line) | Radeon `memcpy` / `avx2_nt` / `avx2_nt_nta` (ns/line) |
|---|---|---|---:|---:|
| **L2 512 KiB** (2.82 ns) | `Upload` (WC) | 1 MiB | 4.39 / 4.09 / 4.43 | 4.14 / 3.93 / 4.17 |
| | `Upload` (WC) | 4 MiB | 5.26 / 5.20 / 5.29 | 5.27 / 5.27 / 5.23 |
| | `Upload` (WC) | 16 MiB | 5.51 / 5.24 / 5.96 | 5.24 / 5.21 / 5.18 |
| | `Upload` (WC) | 32 MiB | 10.40 / 10.33 / 12.45 | 6.52 / 8.65 / 14.28 |
| | `Streaming` (WB) | **1 MiB** | **5.66** / **4.80** / 5.16 | **5.44** / **3.99** / 4.19 |
| | `Streaming` (WB) | 4 MiB | 6.05 / 5.18 / 5.16 | 5.26 / 5.24 / 5.23 |
| | `Streaming` (WB) | 16 MiB | 5.16 / 5.15 / 5.11 | 5.23 / 5.30 / 5.22 |
| **L3 8 MiB** (10.84 ns) | `Upload` (WC) | 1 MiB | 10.75 / 10.85 / 10.84 | 10.85 / 10.88 / 10.84 |
| | `Upload` (WC) | 4 MiB | 10.85 / 10.85 / 10.84 | 10.96 / 10.89 / 10.88 |
| | `Upload` (WC) | 16 MiB | 11.92 / 11.11 / 11.17 | 11.07 / 11.34 / 11.58 |
| | `Upload` (WC) | 32 MiB | 12.97 / 12.23 / 12.36 | 12.36 / 13.99 / 14.25 |
| | `Streaming` (WB) | 1 MiB | 11.15 / 10.92 / 10.91 | 11.17 / 10.88 / 10.83 |
| | `Streaming` (WB) | 16 MiB | 13.39 / 12.47 / 12.66 | 13.72 / 14.96 / 11.78 |

**Takeaways:**
1. On `Upload (WC)`, `memcpy` and `avx2_nt` have effectively identical L2 and L3 cache footprints; residual eviction comes strictly from temporal reads of the **source** buffer.
2. Adding `_MM_HINT_NTA` software prefetches (`avx2_nt_nta`) did not beat `memcpy` reliably and degraded L2 eviction at 32 MiB (`12.45` / `14.28` vs `10.40` / `6.52 ns/line`) by interfering with Zen 4's hardware L1/L2 stream prefetcher.
3. On `Streaming (WB)` at `1 MiB` (below the 1.5 MiB CRT cutoff), `avx2_nt` cut L2 hot-set latency by **−15.2%** (RTX) and **−26.7%** (Radeon) — confirming that write-once buffers should remain on `Upload (WC)` rather than `Streaming (WB)`.

### 3.5 Software Video `PlaneUpload::stage` (Luma Copy + Cb/Cr Interleave, Section 7)

| Profile | Memory | GPU | Scalar (current) µs | AVX2 temporal µs | AVX2 NT µs | L2 chase scalar / NT (ns) |
|---|---|---|---:|---:|---:|---:|
| **1080p 8-bit** (3.11 MiB) | **`Upload` (WC)** *(actual)* | RTX / Radeon | **102.0 / 98.1** | 102.7 / 97.9 | 101.9 / 97.9 | 5.76 / 5.20 · 4.66 / 5.14 |
| 1080p 8-bit (3.11 MiB) | `Streaming` (WB) *(ref)* | RTX / Radeon | 48.2 / 47.9 | 46.7 / 46.6 | 98.0 / 98.0 | 5.21 / 4.79 · 5.19 / 5.13 |
| **4K 10-bit** (24.88 MiB) | **`Upload` (WC)** *(actual)* | RTX / Radeon | **820.1 / 816.0** | 813.5 / 800.9 | 811.4 / 798.6 | 8.40 / 7.92 · 10.85 / 8.63 |
| 4K 10-bit (24.88 MiB) | `Streaming` (WB) *(ref)* | RTX / Radeon | 954.2 / 944.3 | 961.7 / 940.7 | 817.9 / 816.3 | 12.22 / 9.84 · 15.13 / 11.94 |

Because `PlaneUpload` ALREADY allocates `MemoryLocation::Upload` (WC) and LLVM auto-vectorizes the scalar Cb/Cr interleave loop on `x86-64-v2`, current scalar code already runs at the full ~31.7 GB/s DDR5 write ceiling:
- **1080p 8-bit:** **0.1–0.2 µs** difference (0.1–0.2%).
- **4K 10-bit:** **8.7–17.4 µs** difference (1.1–2.1%, `< 0.1%` of a 16.6 ms 60 fps frame).
- In contrast, had `PlaneUpload` used `Streaming (WB)`, 4K 10-bit scalar staging would have regressed by **+16%** (`944–954 µs`) with elevated L2 eviction (`12.2–15.1 ns/line`), which AVX2 NT merely brings back down to what `Upload (WC)` already achieves with portable scalar Rust.

---

## 4. In-Engine Frame p99 & WASAPI Audio Stability (ABBA, Both GPUs)

Measured with `mt_bench --scenario mixed --pack target/audit/sponza.pack --nav-mode async --cap off --upload-mib 16 --upload-chunk-kib 1024`:
- Real 1920×1080 Sponza scene + 2,000 moving objects + 64 skinned Fox characters + 512 colliding Jolt 3D bodies + 64 async Detour navigation queries + live WASAPI audio (128 voices, 9 buses, 26 DSP effects, 8 active streams, 10 ms device period).
- Plus **16 MiB/frame** (`16 × 1 MiB` chunks — deliberately `< 1.5 MiB` so `wb-memcpy` stays temporal while `wb-avx2-nt` uses streaming stores!) copied on the main frame thread inside `Game::present()` immediately prior to transform propagation, extraction, animation, render-graph compilation, and command recording.
- RTX 4060 Ti: 600 frames (120 warm-up, 479 measured). Radeon 2-CU: 360 frames (120 warm-up, 239 measured). ABBA ordering per memory type.

### 4.1 RTX 4060 Ti (Discrete GPU)

| Mode (ABBA) | Upload copy p50 / p99 (µs) | CPU excl. upload p50 / p99 (µs) | Total CPU frame p50 / p99 (µs) | GPU frame p50 (µs) | WASAPI audio render p50 / p99 / max µs (% period) | Late / Empty / Stream underruns |
|---|---:|---:|---:|---:|---|---:|
| `none` (no extra upload) | — | 874.0 / 1,442.4 | 874.0 / 1,442.4 | 1,549.6 | 130 / 210 / 207 (2.1% / 2.1%) | 0 / 0 / 0 |
| `wc-memcpy` (A1) | 559.8 / 664.8 | 877.1 / 1,470.7 | **1,442.3 / 2,073.9** | 1,860.6 | 145 / 230 / 232 (2.3% / 2.3%) | 0 / 0 / 0 |
| `wc-avx2-nt` (B1) | 560.1 / 640.4 | 887.7 / 1,434.9 | 1,452.6 / 2,021.2 | 1,864.4 | 145 / 250 / 335 (2.5% / 3.4%) | 0 / 0 / 0 |
| `wc-avx2-nt` (B2) | 559.3 / 672.8 | 902.4 / 1,491.2 | 1,467.3 / 2,079.1 | 1,876.7 | 150 / 215 / 245 (2.1% / 2.5%) | 0 / 0 / 0 |
| `wc-memcpy` (A2) | 564.8 / 640.7 | 896.5 / 1,439.0 | **1,466.1 / 2,009.5** | 1,868.8 | 150 / 235 / 243 (2.4% / 2.4%) | 0 / 0 / 0 |
| `wb-memcpy` (C1) | 527.6 / 700.9 | 906.3 / 1,495.7 | 1,442.4 / 2,039.8 | 1,887.6 | 145 / 205 / 219 (2.1% / 2.2%) | 0 / 0 / 0 |
| `wb-avx2-nt` (D1) | 576.5 / 707.6 | 927.1 / 1,531.7 | 1,512.0 / 2,109.1 | 1,881.8 | 150 / 235 / 246 (2.4% / 2.5%) | 0 / 0 / 0 |
| `wb-avx2-nt` (D2) | 576.1 / 709.2 | 924.3 / 1,598.5 | 1,508.3 / 2,241.5 | 1,864.7 | 160 / 215 / 217 (2.1% / 2.2%) | 0 / 0 / 0 |
| `wb-memcpy` (C2) | 587.1 / 718.8 | 904.4 / 1,475.0 | 1,499.3 / 2,071.2 | 1,868.7 | 145 / 235 / 279 (2.4% / 2.8%) | 0 / 0 / 0 |

### 4.2 Radeon 2-CU (Integrated UMA GPU — Shared DDR5 Bandwidth)

| Mode (ABBA) | Upload copy p50 / p99 (µs) | CPU excl. upload p50 / p99 (µs) | Total CPU frame p50 / p99 (µs) | GPU frame p50 (µs) | WASAPI audio render p50 / p99 / max µs (% period) | Late / Empty / Stream underruns |
|---|---:|---:|---:|---:|---|---:|
| `none` (no extra upload) | — | 1,242.3 / 2,027.8 | 1,242.3 / 2,027.8 | 22,865.1 | 125 / 175 / 202 (1.8% / 2.0%) | 0 / 0 / 0 |
| `wc-memcpy` (A1) | **612.0 / 764.5** | 1,196.8 / 1,824.5 | **1,820.6 / 2,491.7** | 22,927.9 | 110 / 165 / 179 (1.7% / 1.8%) | 0 / 0 / 0 |
| `wc-avx2-nt` (B1) | 634.3 / 903.2 | 1,270.6 / 1,882.2 | 1,913.8 / 2,674.3 | 22,898.3 | 125 / 190 / 370 (1.9% / 3.7%) | 0 / 0 / 0 |
| `wc-avx2-nt` (B2) | 612.9 / 726.8 | 1,237.9 / 1,878.5 | 1,857.4 / 2,516.3 | 22,910.8 | 110 / 175 / 197 (1.8% / 2.0%) | 0 / 0 / 0 |
| `wc-memcpy` (A2) | **623.1 / 791.3** | 1,251.6 / 2,039.7 | **1,887.3 / 2,756.9** | 22,901.3 | 120 / 175 / 223 (1.8% / 2.2%) | 0 / 0 / 0 |
| `wb-memcpy` (C1) | 780.7 / 1,014.0 | 1,250.2 / 1,921.7 | 2,031.5 / 2,770.1 | 22,888.8 | 115 / 175 / 216 (1.8% / 2.2%) | 0 / 0 / 0 |
| `wb-avx2-nt` (D1) | 614.3 / 803.5 | 1,235.4 / 1,862.0 | 1,865.2 / 2,511.0 | 22,875.6 | 115 / 180 / 211 (1.8% / 2.1%) | 0 / 0 / 0 |
| `wb-avx2-nt` (D2) | 630.8 / 851.5 | 1,257.5 / 1,929.0 | 1,891.2 / 2,630.9 | 22,919.0 | 120 / 195 / 242 (1.9% / 2.4%) | 0 / 0 / 0 |
| `wb-memcpy` (C2) | 825.9 / 1,106.8 | 1,252.0 / 1,925.0 | 2,083.4 / 2,771.0 | 22,859.7 | 115 / 180 / 208 (1.8% / 2.1%) | 0 / 0 / 0 |

*(Process-wide allocator counts across all threads including streaming/audio threads were unchanged between `none` and all upload-stress runs — 2,307 vs 2,264–2,357 on RTX and 703 vs 695–703 on Radeon — confirming zero allocations from the upload stress path itself.)*

### Key In-Engine Findings

1. **On `Upload (WC)` (the engine's real staging memory), explicit `avx2_nt` delivers zero improvement on either GPU:**
   - RTX 4060 Ti: `wc-memcpy` total CPU p50 **1,442.3–1,466.1 µs** (p99 **2,009.5–2,073.9 µs**) vs `wc-avx2-nt` **1,452.6–1,467.3 µs** (p99 **2,021.2–2,079.1 µs**).
   - Radeon 2-CU: `wc-memcpy` total CPU p50 **1,820.6–1,887.3 µs** (p99 **2,491.7–2,756.9 µs**) vs `wc-avx2-nt` **1,857.4–1,913.8 µs** (p99 **2,516.3–2,674.3 µs**).
2. **On Radeon 2-CU (UMA), `Upload (WC)` already eliminates the exact RFO bottleneck that hurts `Streaming (WB)`:**
   - Copying `16 × 1 MiB` into `Streaming (WB)` with temporal `memcpy` (below the 1.5 MiB CRT threshold) suffers **+25–33% copy slowdown** (**780.7–825.9 µs** vs **612.0–623.1 µs** on WC) and **+175–200 µs** higher CPU frame p50 because RFO doubles shared DDR5 traffic while the iGPU renders 1080p Sponza.
   - `wb-avx2-nt` recovers the RFO loss (**614.3–630.8 µs**), matching what `Upload (WC)` + plain `memcpy` (**612.0–623.1 µs**) already achieves with no SIMD intrinsics and no `sfence`.
3. **WASAPI audio stability is rock-solid across every configuration:**
   - Across all 18 runs (~5,900 WASAPI callbacks total, 128 voices / 9 buses / 26 DSP effects / 8 streams + 16 MiB/frame main-thread staging load): **0 late wakes, 0 empty wakes, 0 stream underruns**.
   - Audio render p99 stayed at **2.1–2.5%** (RTX) and **1.7–1.9%** (Radeon) of the 10 ms device period with no benefit from NT stores.

---

## 5. Decision, Applicability Boundaries & Engineering Guidelines

**MT-12 closes with a verified negative result for manual runtime NT-store intrinsics on `ref-1`:**

1. **No runtime changes to `engine_render`, `engine_video`, `engine_streaming`, or `engine_core`.** Replacing `copy_from_slice` / `PlaneUpload::stage` with manual SSE2/AVX2 streaming stores adds `unsafe` x86-specific maintenance and per-copy `sfence` overhead (`−3.5%` to `−14%` on `16–64 KiB` copies) while producing **0%** real-frame or audio improvement on the engine's actual WC staging mappings on `ref-1`.
2. **Scope & limits of this conclusion:**
   - Verified on `ref-1` (Ryzen 7 7700 Zen 4, Windows 11 dynamic `VCRUNTIME140.dll` MSVC 14.51, RTX 4060 Ti 617.42, Radeon 2-CU 26.8.1). Other CPUs (e.g. Intel hybrid P/E, older DDR4 platforms), static CRT builds, or drivers that expose `HOST_CACHED` on `Upload` buffers could exhibit different thresholds or RFO behavior.
   - Cache pressure was assessed via indirect pointer-chasing (`ChaseRing`) and in-engine CPU stages; direct hardware PMU L2/L3 miss counters remain unverified until measured under an elevated ETW session.
3. **Preserve the WC vs WB memory split (`engine_rhi::MemoryLocation`):**
   - **Write-once CPU -> GPU staging** (`TexturePool::add`, `GeometryPool::record_uploads`, `PlaneUpload`, `UploadRing`, `GpuScene`) MUST stay on `MemoryLocation::Upload` or `Dynamic` (WC). This is especially valuable on UMA integrated GPUs (Radeon 2-CU), where WC avoids RFO DRAM contention automatically.
   - **CPU read-back / decompression buffers** (`TexturePool::staging` ring for `zstd` per ADR 0057, `decode_mesh_level` `AlignedBuffer`, `Readback`) MUST stay on `MemoryLocation::Streaming` / `Readback` (WB `HOST_CACHED`) or process RAM and MUST NOT use NT stores (2.3–7.5× immediate read-back penalty; 25–40× `zstd` slowdown).
4. **Future trigger to revisit:** If a new subsystem must perform high-frequency write-once sequential CPU copies in the `256 KiB–1.5 MiB` chunk size band into a `HOST_CACHED` WB buffer (below the observed `VCRUNTIME140.dll` cutoff) where `MemoryLocation::Upload` (WC) cannot be used, or if COMP-4 testing reveals a target GPU/driver where `Upload` maps as WB `HOST_CACHED`, re-run `nt_store_bench` and `mt_bench --upload-stress` (and elevated PMU counters if needed) before adding NT intrinsics.
