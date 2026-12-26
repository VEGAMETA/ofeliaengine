//! MT-12 benchmark: ordinary `memcpy` vs SSE2 / AVX2 / AVX-512 non-temporal streaming
//! stores across 16 KiB–64 MiB on Vulkan mapped memory (`Upload` WC, `Dynamic` BAR WC,
//! `Streaming` HOST_CACHED WB) and plain process RAM, plus `_mm_sfence` cost, immediate
//! reuse penalty, L2/L3 hot working-set cache pollution, GPU transfer throughput, and
//! software video (`PlaneUpload`) Y + CbCr interleave staging.
//!
//! ```text
//! $env:VK_LOADER_LAYERS_DISABLE='~implicit~'
//! cargo run -p engine_render --release --example nt_store_bench
//! $env:ENGINE_ADAPTER='radeon'
//! cargo run -p engine_render --release --example nt_store_bench
//! ```

#![allow(
    missing_docs,
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    clippy::too_many_lines
)]

#[cfg(not(target_arch = "x86_64"))]
fn main() {
    println!("nt_store_bench requires x86_64");
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use core::arch::x86_64::*;
    use core::hint::black_box;
    use engine_rhi::ash::vk;
    use engine_rhi::{
        AdapterPreference, Allocation, Allocator, Device, Instance, InstanceDesc, MemoryLocation,
    };
    use std::time::Instant;

    const SIZES: [usize; 9] = [
        16 << 10,
        64 << 10,
        256 << 10,
        1 << 20,
        2 << 20,
        4 << 20,
        16 << 20,
        32 << 20,
        64 << 20,
    ];

    const MAX_BYTES: usize = 64 << 20;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum CopyKind {
        Memcpy,
        Avx2Temporal,
        Sse2Nt,
        Avx2Nt,
        Avx2NtNta,
        Avx512Nt,
    }

    impl CopyKind {
        fn name(self) -> &'static str {
            match self {
                Self::Memcpy => "memcpy",
                Self::Avx2Temporal => "avx2_temporal",
                Self::Sse2Nt => "sse2_nt",
                Self::Avx2Nt => "avx2_nt",
                Self::Avx2NtNta => "avx2_nt_nta",
                Self::Avx512Nt => "avx512_nt",
            }
        }

        fn supported(self) -> bool {
            match self {
                Self::Memcpy | Self::Sse2Nt => true,
                Self::Avx2Temporal | Self::Avx2Nt | Self::Avx2NtNta => {
                    is_x86_feature_detected!("avx2")
                }
                Self::Avx512Nt => is_x86_feature_detected!("avx512f"),
            }
        }
    }

    /// Plain `copy_nonoverlapping` (`memcpy`).
    ///
    /// # Safety
    /// `src` and `dst` must be valid for `len` bytes and non-overlapping.
    #[inline(never)]
    unsafe fn copy_memcpy(dst: *mut u8, src: *const u8, len: usize) {
        // SAFETY: forwarded from caller.
        unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
    }

    /// SSE2 non-temporal streaming copy (`_mm_stream_si128`, 16-byte aligned destination,
    /// 4× unrolled per 64-byte cache line), optionally ending with `_mm_sfence()`.
    ///
    /// # Safety
    /// `src` and `dst` must be valid for `len` bytes and non-overlapping.
    #[inline(never)]
    unsafe fn copy_sse2_nt(mut dst: *mut u8, mut src: *const u8, mut len: usize, fence: bool) {
        if len < 64 {
            // SAFETY: within bounds and non-overlapping.
            unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
            return;
        }
        let misalign = (dst as usize) & 15;
        if misalign != 0 {
            let head = 16 - misalign;
            // SAFETY: `head <= 15 < len`.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, head);
                dst = dst.add(head);
                src = src.add(head);
            }
            len -= head;
        }
        // SAFETY: `dst` is 16-byte aligned; loop stays strictly within `len`.
        unsafe {
            while len >= 64 {
                let v0 = _mm_loadu_si128(src.cast::<__m128i>());
                let v1 = _mm_loadu_si128(src.add(16).cast::<__m128i>());
                let v2 = _mm_loadu_si128(src.add(32).cast::<__m128i>());
                let v3 = _mm_loadu_si128(src.add(48).cast::<__m128i>());
                _mm_stream_si128(dst.cast::<__m128i>(), v0);
                _mm_stream_si128(dst.add(16).cast::<__m128i>(), v1);
                _mm_stream_si128(dst.add(32).cast::<__m128i>(), v2);
                _mm_stream_si128(dst.add(48).cast::<__m128i>(), v3);
                src = src.add(64);
                dst = dst.add(64);
                len -= 64;
            }
            while len >= 16 {
                let v = _mm_loadu_si128(src.cast::<__m128i>());
                _mm_stream_si128(dst.cast::<__m128i>(), v);
                src = src.add(16);
                dst = dst.add(16);
                len -= 16;
            }
            if len > 0 {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
            if fence {
                _mm_sfence();
            }
        }
    }

    /// AVX2 temporal copy (`_mm256_storeu_si256`, 4× unrolled = 128 B/iter) to isolate
    /// hand-unrolled SIMD vector loops from MSVC CRT `memcpy` / `rep movsb`.
    ///
    /// # Safety
    /// Caller must verify `is_x86_feature_detected!("avx2")`; pointers valid & disjoint.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn copy_avx2_temporal(mut dst: *mut u8, mut src: *const u8, mut len: usize) {
        // SAFETY: AVX2 enabled by caller; bounds checked per iteration.
        unsafe {
            while len >= 128 {
                let v0 = _mm256_loadu_si256(src.cast::<__m256i>());
                let v1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
                let v2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
                let v3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
                _mm256_storeu_si256(dst.cast::<__m256i>(), v0);
                _mm256_storeu_si256(dst.add(32).cast::<__m256i>(), v1);
                _mm256_storeu_si256(dst.add(64).cast::<__m256i>(), v2);
                _mm256_storeu_si256(dst.add(96).cast::<__m256i>(), v3);
                src = src.add(128);
                dst = dst.add(128);
                len -= 128;
            }
            while len >= 32 {
                let v = _mm256_loadu_si256(src.cast::<__m256i>());
                _mm256_storeu_si256(dst.cast::<__m256i>(), v);
                src = src.add(32);
                dst = dst.add(32);
                len -= 32;
            }
            if len > 0 {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
        }
    }

    /// AVX2 non-temporal streaming copy (`_mm256_stream_si256`, 32-byte aligned destination,
    /// 4× unrolled = 128 B / 2 cache lines per iteration), optionally ending with `_mm_sfence()`.
    ///
    /// # Safety
    /// Caller must verify `is_x86_feature_detected!("avx2")`; pointers valid & disjoint.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn copy_avx2_nt(mut dst: *mut u8, mut src: *const u8, mut len: usize, fence: bool) {
        if len < 128 {
            // SAFETY: within bounds and non-overlapping.
            unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
            return;
        }
        let misalign = (dst as usize) & 31;
        if misalign != 0 {
            let head = 32 - misalign;
            // SAFETY: `head <= 31 < len`.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, head);
                dst = dst.add(head);
                src = src.add(head);
            }
            len -= head;
        }
        // SAFETY: `dst` is 32-byte aligned; AVX2 verified by caller.
        unsafe {
            while len >= 128 {
                let v0 = _mm256_loadu_si256(src.cast::<__m256i>());
                let v1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
                let v2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
                let v3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v0);
                _mm256_stream_si256(dst.add(32).cast::<__m256i>(), v1);
                _mm256_stream_si256(dst.add(64).cast::<__m256i>(), v2);
                _mm256_stream_si256(dst.add(96).cast::<__m256i>(), v3);
                src = src.add(128);
                dst = dst.add(128);
                len -= 128;
            }
            while len >= 32 {
                let v = _mm256_loadu_si256(src.cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v);
                src = src.add(32);
                dst = dst.add(32);
                len -= 32;
            }
            if len > 0 {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
            if fence {
                _mm_sfence();
            }
        }
    }

    /// AVX2 non-temporal streaming copy with `_MM_HINT_NTA` source prefetches (tests whether
    /// non-temporal source hints prevent L3 victim-cache pollution from the source buffer).
    ///
    /// # Safety
    /// Caller must verify `is_x86_feature_detected!("avx2")`; pointers valid & disjoint.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn copy_avx2_nt_nta(mut dst: *mut u8, mut src: *const u8, mut len: usize, fence: bool) {
        if len < 128 {
            // SAFETY: within bounds and non-overlapping.
            unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
            return;
        }
        let misalign = (dst as usize) & 31;
        if misalign != 0 {
            let head = 32 - misalign;
            // SAFETY: `head <= 31 < len`.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, head);
                dst = dst.add(head);
                src = src.add(head);
            }
            len -= head;
        }
        // SAFETY: `dst` is 32-byte aligned; prefetches stay within `len`.
        unsafe {
            while len >= 768 {
                _mm_prefetch(src.add(512).cast::<i8>(), _MM_HINT_NTA);
                _mm_prefetch(src.add(576).cast::<i8>(), _MM_HINT_NTA);
                let v0 = _mm256_loadu_si256(src.cast::<__m256i>());
                let v1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
                let v2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
                let v3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v0);
                _mm256_stream_si256(dst.add(32).cast::<__m256i>(), v1);
                _mm256_stream_si256(dst.add(64).cast::<__m256i>(), v2);
                _mm256_stream_si256(dst.add(96).cast::<__m256i>(), v3);
                src = src.add(128);
                dst = dst.add(128);
                len -= 128;
            }
            while len >= 128 {
                let v0 = _mm256_loadu_si256(src.cast::<__m256i>());
                let v1 = _mm256_loadu_si256(src.add(32).cast::<__m256i>());
                let v2 = _mm256_loadu_si256(src.add(64).cast::<__m256i>());
                let v3 = _mm256_loadu_si256(src.add(96).cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v0);
                _mm256_stream_si256(dst.add(32).cast::<__m256i>(), v1);
                _mm256_stream_si256(dst.add(64).cast::<__m256i>(), v2);
                _mm256_stream_si256(dst.add(96).cast::<__m256i>(), v3);
                src = src.add(128);
                dst = dst.add(128);
                len -= 128;
            }
            while len >= 32 {
                let v = _mm256_loadu_si256(src.cast::<__m256i>());
                _mm256_stream_si256(dst.cast::<__m256i>(), v);
                src = src.add(32);
                dst = dst.add(32);
                len -= 32;
            }
            if len > 0 {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
            if fence {
                _mm_sfence();
            }
        }
    }

    /// AVX-512 non-temporal streaming copy (`_mm512_stream_si512`, 64-byte aligned destination,
    /// 2× unrolled = 128 B / 2 full cache lines per iteration) for Zen 4 comparison.
    ///
    /// # Safety
    /// Caller must verify `is_x86_feature_detected!("avx512f")`; pointers valid & disjoint.
    #[target_feature(enable = "avx512f")]
    #[inline(never)]
    unsafe fn copy_avx512_nt(mut dst: *mut u8, mut src: *const u8, mut len: usize, fence: bool) {
        if len < 128 {
            // SAFETY: within bounds and non-overlapping.
            unsafe { core::ptr::copy_nonoverlapping(src, dst, len) };
            return;
        }
        let misalign = (dst as usize) & 63;
        if misalign != 0 {
            let head = 64 - misalign;
            // SAFETY: `head <= 63 < len`.
            unsafe {
                core::ptr::copy_nonoverlapping(src, dst, head);
                dst = dst.add(head);
                src = src.add(head);
            }
            len -= head;
        }
        // SAFETY: `dst` is 64-byte aligned; AVX-512F verified by caller.
        unsafe {
            while len >= 128 {
                let v0 = _mm512_loadu_si512(src.cast::<__m512i>());
                let v1 = _mm512_loadu_si512(src.add(64).cast::<__m512i>());
                _mm512_stream_si512(dst.cast::<__m512i>(), v0);
                _mm512_stream_si512(dst.add(64).cast::<__m512i>(), v1);
                src = src.add(128);
                dst = dst.add(128);
                len -= 128;
            }
            while len >= 64 {
                let v = _mm512_loadu_si512(src.cast::<__m512i>());
                _mm512_stream_si512(dst.cast::<__m512i>(), v);
                src = src.add(64);
                dst = dst.add(64);
                len -= 64;
            }
            if len > 0 {
                core::ptr::copy_nonoverlapping(src, dst, len);
            }
            if fence {
                _mm_sfence();
            }
        }
    }

    /// Dispatches copy variant `kind`.
    ///
    /// # Safety
    /// Caller must verify `kind.supported()`; `src` and `dst` must be valid for `len` bytes
    /// and non-overlapping.
    unsafe fn run_copy(kind: CopyKind, dst: *mut u8, src: *const u8, len: usize, fence: bool) {
        debug_assert!(kind.supported(), "unsupported copy kind `{}`", kind.name());
        // SAFETY: CPU features verified by caller.
        unsafe {
            match kind {
                CopyKind::Memcpy => copy_memcpy(dst, src, len),
                CopyKind::Avx2Temporal => copy_avx2_temporal(dst, src, len),
                CopyKind::Sse2Nt => copy_sse2_nt(dst, src, len, fence),
                CopyKind::Avx2Nt => copy_avx2_nt(dst, src, len, fence),
                CopyKind::Avx2NtNta => copy_avx2_nt_nta(dst, src, len, fence),
                CopyKind::Avx512Nt => copy_avx512_nt(dst, src, len, fence),
            }
        }
    }

    /// AVX2 8-bit Cb/Cr interleave: interleaves `cb` and `cr` (each `row` bytes) into
    /// `dst` (`2 * row` bytes) with either temporal or non-temporal stores.
    ///
    /// # Safety
    /// Caller must verify `is_x86_feature_detected!("avx2")`; buffers disjoint & in bounds.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn interleave_u8_avx2(
        mut dst: *mut u8,
        mut cb: *const u8,
        mut cr: *const u8,
        mut count: usize,
        nt: bool,
    ) {
        // Align destination to 32 bytes for streaming stores (each input element produces 2 output bytes).
        if nt {
            while count > 0 && ((dst as usize) & 31) != 0 {
                // SAFETY: `count > 0`, within bounds.
                unsafe {
                    *dst = *cb;
                    *dst.add(1) = *cr;
                    dst = dst.add(2);
                    cb = cb.add(1);
                    cr = cr.add(1);
                }
                count -= 1;
            }
        }
        // SAFETY: `dst` is 32-byte aligned when `nt == true`; 32 input bytes -> 64 output bytes.
        unsafe {
            while count >= 32 {
                let b = _mm256_loadu_si256(cb.cast::<__m256i>());
                let r = _mm256_loadu_si256(cr.cast::<__m256i>());
                let lo = _mm256_unpacklo_epi8(b, r);
                let hi = _mm256_unpackhi_epi8(b, r);
                let out0 = _mm256_permute2x128_si256(lo, hi, 0x20);
                let out1 = _mm256_permute2x128_si256(lo, hi, 0x31);
                if nt {
                    _mm256_stream_si256(dst.cast::<__m256i>(), out0);
                    _mm256_stream_si256(dst.add(32).cast::<__m256i>(), out1);
                } else {
                    _mm256_storeu_si256(dst.cast::<__m256i>(), out0);
                    _mm256_storeu_si256(dst.add(32).cast::<__m256i>(), out1);
                }
                cb = cb.add(32);
                cr = cr.add(32);
                dst = dst.add(64);
                count -= 32;
            }
            while count > 0 {
                *dst = *cb;
                *dst.add(1) = *cr;
                dst = dst.add(2);
                cb = cb.add(1);
                cr = cr.add(1);
                count -= 1;
            }
        }
    }

    /// AVX2 16-bit (10-bit video) Cb/Cr interleave: interleaves `cb` and `cr` (each `count`
    /// u16 samples) into `dst` (`count * 4` bytes) with temporal or non-temporal stores.
    ///
    /// # Safety
    /// Caller must verify `is_x86_feature_detected!("avx2")`; buffers disjoint & in bounds.
    #[target_feature(enable = "avx2")]
    #[inline(never)]
    unsafe fn interleave_u16_avx2(
        mut dst: *mut u8,
        mut cb: *const u8,
        mut cr: *const u8,
        mut count: usize,
        nt: bool,
    ) {
        if nt {
            while count > 0 && ((dst as usize) & 31) != 0 {
                // SAFETY: `count > 0`, within bounds.
                unsafe {
                    core::ptr::copy_nonoverlapping(cb, dst, 2);
                    core::ptr::copy_nonoverlapping(cr, dst.add(2), 2);
                    dst = dst.add(4);
                    cb = cb.add(2);
                    cr = cr.add(2);
                }
                count -= 1;
            }
        }
        // SAFETY: `dst` is 32-byte aligned when `nt == true`; 16 u16 samples -> 64 output bytes.
        unsafe {
            while count >= 16 {
                let b = _mm256_loadu_si256(cb.cast::<__m256i>());
                let r = _mm256_loadu_si256(cr.cast::<__m256i>());
                let lo = _mm256_unpacklo_epi16(b, r);
                let hi = _mm256_unpackhi_epi16(b, r);
                let out0 = _mm256_permute2x128_si256(lo, hi, 0x20);
                let out1 = _mm256_permute2x128_si256(lo, hi, 0x31);
                if nt {
                    _mm256_stream_si256(dst.cast::<__m256i>(), out0);
                    _mm256_stream_si256(dst.add(32).cast::<__m256i>(), out1);
                } else {
                    _mm256_storeu_si256(dst.cast::<__m256i>(), out0);
                    _mm256_storeu_si256(dst.add(32).cast::<__m256i>(), out1);
                }
                cb = cb.add(32);
                cr = cr.add(32);
                dst = dst.add(64);
                count -= 16;
            }
            while count > 0 {
                core::ptr::copy_nonoverlapping(cb, dst, 2);
                core::ptr::copy_nonoverlapping(cr, dst.add(2), 2);
                dst = dst.add(4);
                cb = cb.add(2);
                cr = cr.add(2);
                count -= 1;
            }
        }
    }

    /// Synthetic decoded YCbCr 4:2:0 plane descriptors matching `engine_video::convert::PlaneUpload`.
    struct VideoPlanes<'a> {
        luma: &'a [u8],
        luma_stride: usize,
        cb: &'a [u8],
        cb_stride: usize,
        cr: &'a [u8],
        cr_stride: usize,
        w: usize,
        h: usize,
        sample: usize,
        chroma_offset: usize,
    }

    /// Scalar reference matching current `engine_video::convert::PlaneUpload::stage`.
    fn stage_video_scalar(mapped: &mut [u8], p: &VideoPlanes<'_>) {
        let row = p.w * p.sample;
        for y in 0..p.h {
            let from = y * p.luma_stride;
            mapped[y * row..(y + 1) * row].copy_from_slice(&p.luma[from..from + row]);
        }
        let (cw, ch) = (p.w / 2, p.h / 2);
        let crow = cw * p.sample;
        for y in 0..ch {
            let cb = &p.cb[y * p.cb_stride..y * p.cb_stride + crow];
            let cr = &p.cr[y * p.cr_stride..y * p.cr_stride + crow];
            let to =
                &mut mapped[p.chroma_offset + y * 2 * crow..p.chroma_offset + (y + 1) * 2 * crow];
            if p.sample == 1 {
                for ((pair, &b), &r) in to.chunks_exact_mut(2).zip(cb).zip(cr) {
                    pair[0] = b;
                    pair[1] = r;
                }
            } else {
                for ((pair, b), r) in to
                    .chunks_exact_mut(4)
                    .zip(cb.chunks_exact(2))
                    .zip(cr.chunks_exact(2))
                {
                    pair[..2].copy_from_slice(b);
                    pair[2..].copy_from_slice(r);
                }
            }
        }
    }

    /// AVX2 video plane staging (either temporal or non-temporal stores + single `sfence`).
    /// Caller must verify `is_x86_feature_detected!("avx2")`.
    fn stage_video_avx2(mapped: &mut [u8], p: &VideoPlanes<'_>, nt: bool) {
        debug_assert!(is_x86_feature_detected!("avx2"));
        let row = p.w * p.sample;
        let dst_base = mapped.as_mut_ptr();
        for y in 0..p.h {
            // SAFETY: within `luma` and `mapped`, non-overlapping, AVX2 checked by caller.
            unsafe {
                let s = p.luma.as_ptr().add(y * p.luma_stride);
                let d = dst_base.add(y * row);
                if nt {
                    copy_avx2_nt(d, s, row, false);
                } else {
                    copy_avx2_temporal(d, s, row);
                }
            }
        }
        let (cw, ch) = (p.w / 2, p.h / 2);
        let crow = cw * p.sample;
        for y in 0..ch {
            // SAFETY: within `cb`, `cr`, `mapped`, non-overlapping.
            unsafe {
                let cb = p.cb.as_ptr().add(y * p.cb_stride);
                let cr = p.cr.as_ptr().add(y * p.cr_stride);
                let d = dst_base.add(p.chroma_offset + y * 2 * crow);
                if p.sample == 1 {
                    interleave_u8_avx2(d, cb, cr, cw, nt);
                } else {
                    interleave_u16_avx2(d, cb, cr, cw, nt);
                }
            }
        }
        if nt {
            // SAFETY: single fence after staging both planes.
            unsafe { _mm_sfence() };
        }
    }

    /// Randomized cache-line pointer-chasing ring to measure L2/L3 hot-working-set eviction.
    struct ChaseRing {
        /// One `usize` next-index per 64-byte cache line (`stride = 8` usizes).
        buf: Vec<usize>,
        lines: usize,
    }

    impl ChaseRing {
        fn new(bytes: usize) -> Self {
            let lines = (bytes / 64).max(16);
            // Sattolo's algorithm creates a single random cycle visiting every cache line once.
            let mut perm: Vec<usize> = (0..lines).collect();
            let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
            for i in (1..lines).rev() {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let j = (rng as usize) % i;
                perm.swap(i, j);
            }
            let mut buf = vec![0usize; lines * 8];
            for (idx, &next) in perm.iter().enumerate() {
                buf[idx * 8] = next * 8;
            }
            Self { buf, lines }
        }

        /// Walks `steps` cache lines sequentially (data-dependent loads thwart HW prefetch).
        #[inline(never)]
        fn walk(&self, steps: usize) -> usize {
            let ptr = self.buf.as_ptr();
            let mut cur = 0usize;
            for _ in 0..steps {
                // SAFETY: every link in `buf` points to a valid `k * 8 < buf.len()`.
                cur = unsafe { *ptr.add(cur) };
            }
            black_box(cur)
        }
    }

    fn median(samples: &mut [f64]) -> f64 {
        samples.sort_by(f64::total_cmp);
        samples[samples.len() / 2]
    }

    fn format_size(bytes: usize) -> String {
        if bytes >= (1 << 20) {
            format!("{} MiB", bytes >> 20)
        } else {
            format!("{} KiB", bytes >> 10)
        }
    }

    fn format_flags(f: vk::MemoryPropertyFlags) -> String {
        let mut parts = Vec::new();
        if f.contains(vk::MemoryPropertyFlags::DEVICE_LOCAL) {
            parts.push("DEVICE_LOCAL");
        }
        if f.contains(vk::MemoryPropertyFlags::HOST_VISIBLE) {
            parts.push("HOST_VISIBLE");
        }
        if f.contains(vk::MemoryPropertyFlags::HOST_COHERENT) {
            parts.push("HOST_COHERENT");
        }
        if f.contains(vk::MemoryPropertyFlags::HOST_CACHED) {
            parts.push("HOST_CACHED");
        }
        parts.join(" | ")
    }

    fn alloc_aligned(bytes: usize) -> Vec<u8> {
        let mut v = vec![0u8; bytes + 64];
        for (i, b) in v.iter_mut().enumerate() {
            *b = ((i.wrapping_mul(31)) ^ (i >> 7)) as u8;
        }
        v
    }

    fn aligned_ptr(v: &mut [u8]) -> *mut u8 {
        let p = v.as_mut_ptr() as usize;
        let off = (64 - (p & 63)) & 63;
        // SAFETY: callers allocate `+ 64` extra bytes.
        unsafe { v.as_mut_ptr().add(off) }
    }

    /// Runs a focused PMC-friendly loop when invoked with `--pmc-loop`.
    fn run_pmc_mode(args: &[String], allocator: &mut Allocator) {
        let kind = match args[0].as_str() {
            "memcpy" => CopyKind::Memcpy,
            "avx2_temporal" => CopyKind::Avx2Temporal,
            "sse2_nt" => CopyKind::Sse2Nt,
            "avx2_nt" => CopyKind::Avx2Nt,
            "avx2_nt_nta" => CopyKind::Avx2NtNta,
            "avx512_nt" => CopyKind::Avx512Nt,
            other => panic!("unknown kind: {other}"),
        };
        assert!(
            kind.supported(),
            "copy kind `{}` is not supported on this CPU",
            kind.name()
        );
        let loc = match args[1].as_str() {
            "upload" => Some(MemoryLocation::Upload),
            "dynamic" => Some(MemoryLocation::Dynamic),
            "streaming" => Some(MemoryLocation::Streaming),
            "ram" => None,
            other => panic!("unknown memory: {other}"),
        };
        let size_bytes: usize = args[2].parse::<usize>().unwrap() << 10;
        let iters: usize = args[3].parse().unwrap();

        let mut src_vec = alloc_aligned(size_bytes);
        let src_ptr = aligned_ptr(&mut src_vec) as *const u8;
        let mut ram_vec = alloc_aligned(size_bytes);
        let mut vk_alloc: Option<(vk::Buffer, Allocation)> = None;
        let dst_ptr = if let Some(location) = loc {
            let (buf, mut alloc) = allocator
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(size_bytes as u64)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                    location,
                )
                .unwrap();
            let ptr = alloc.mapped_slice_mut().unwrap().as_mut_ptr();
            vk_alloc = Some((buf, alloc));
            ptr
        } else {
            aligned_ptr(&mut ram_vec)
        };
        let ring = ChaseRing::new(512 << 10);
        // Warm up working set and destination.
        black_box(ring.walk(ring.lines * 2));
        // SAFETY: disjoint buffers of `size_bytes`.
        unsafe { run_copy(kind, dst_ptr, src_ptr, size_bytes, true) };

        let t0 = Instant::now();
        let mut chase_ns = 0.0f64;
        for _ in 0..iters {
            // SAFETY: disjoint buffers of `size_bytes`.
            unsafe { run_copy(kind, dst_ptr, src_ptr, size_bytes, true) };
            let tc = Instant::now();
            black_box(ring.walk(ring.lines));
            chase_ns += tc.elapsed().as_secs_f64() * 1e9;
        }
        let total_s = t0.elapsed().as_secs_f64();
        let copy_s = total_s - chase_ns * 1e-9;
        let gbps = (size_bytes as f64 * iters as f64) / copy_s / 1e9;
        let ns_per_line = chase_ns / (iters as f64 * ring.lines as f64);
        println!(
            "PMC_RESULT kind={} mem={} size={}KiB iters={} copy_gbps={:.2} l2_chase_ns={:.2} total_ms={:.1}",
            kind.name(),
            args[1],
            size_bytes >> 10,
            iters,
            gbps,
            ns_per_line,
            total_s * 1e3
        );
        if let Some((buf, alloc)) = vk_alloc {
            // SAFETY: buffer never submitted to GPU.
            unsafe { allocator.destroy_buffer(buf, alloc) };
        }
    }

    pub(crate) fn run() {
        let args: Vec<String> = std::env::args().skip(1).collect();

        let instance = Instance::new(&InstanceDesc {
            app_name: String::from("nt_store_bench"),
            validation: false,
            ..InstanceDesc::default()
        })
        .unwrap();
        let adapter = instance
            .select_adapter(
                &AdapterPreference::from_env().unwrap_or(AdapterPreference::HighPerformance),
            )
            .unwrap();
        let device = Device::new(&instance, &adapter).unwrap();
        let mut allocator = Allocator::new(&device);

        if args.first().map(String::as_str) == Some("--pmc-loop") {
            run_pmc_mode(&args[1..], &mut allocator);
            return;
        }

        let kinds: Vec<CopyKind> = [
            CopyKind::Memcpy,
            CopyKind::Avx2Temporal,
            CopyKind::Sse2Nt,
            CopyKind::Avx2Nt,
            CopyKind::Avx2NtNta,
            CopyKind::Avx512Nt,
        ]
        .into_iter()
        .filter(|k| k.supported())
        .collect();

        println!("## MT-12 Non-Temporal Stores Benchmark");
        println!();
        println!("Device: {}", device.adapter().summary());
        println!(
            "CPU features: SSE2=true, AVX2={}, AVX-512F={}",
            is_x86_feature_detected!("avx2"),
            is_x86_feature_detected!("avx512f")
        );
        println!();

        // 1. Vulkan memory types actually selected on this GPU.
        // SAFETY: querying physical device memory properties.
        let mem_props = unsafe {
            instance
                .raw()
                .get_physical_device_memory_properties(adapter.physical())
        };
        println!("### 1. Selected Vulkan memory types");
        println!();
        println!("| MemoryLocation | Type Index | Property Flags | Heap Index | Heap Size |");
        println!("|---|---:|---|---:|---:|");
        for (name, loc) in [
            ("Upload", MemoryLocation::Upload),
            ("Dynamic", MemoryLocation::Dynamic),
            ("Streaming", MemoryLocation::Streaming),
            ("Readback", MemoryLocation::Readback),
        ] {
            let (buf, alloc) = allocator
                .create_buffer(
                    &vk::BufferCreateInfo::default()
                        .size(64 << 10)
                        .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                    loc,
                )
                .unwrap();
            let mt = alloc.memory_type() as usize;
            let ty = mem_props.memory_types[mt];
            let heap = mem_props.memory_heaps[ty.heap_index as usize];
            println!(
                "| {name} | {mt} | `{}` | {} | {:.1} GiB |",
                format_flags(ty.property_flags),
                ty.heap_index,
                heap.size as f64 / (1024.0 * 1024.0 * 1024.0)
            );
            // SAFETY: never submitted.
            unsafe { allocator.destroy_buffer(buf, alloc) };
        }
        println!();

        // Prepare source data (64 MiB + alignment padding) and verify correctness across
        // aligned & misaligned pointers first.
        let mut src_vec = alloc_aligned(MAX_BYTES + 64);
        let src_base = aligned_ptr(&mut src_vec);
        {
            let mut verify_dst = alloc_aligned(8192 + 64);
            let dst_base = aligned_ptr(&mut verify_dst);
            for &kind in &kinds {
                for (soff, doff, len) in [(0, 0, 4096), (3, 7, 4093), (1, 13, 191), (5, 29, 8111)] {
                    // SAFETY: within `verify_dst` and `src_vec`.
                    unsafe {
                        core::ptr::write_bytes(dst_base.add(doff), 0xCC, len);
                        run_copy(kind, dst_base.add(doff), src_base.add(soff), len, true);
                        let got = core::slice::from_raw_parts(dst_base.add(doff), len);
                        let exp = core::slice::from_raw_parts(src_base.add(soff), len);
                        assert_eq!(
                            got,
                            exp,
                            "{} mismatch at ({soff}, {doff}, {len})",
                            kind.name()
                        );
                    }
                }
            }
        }

        // 2. Throughput sweep: 16 KiB .. 64 MiB across Upload (WC), Dynamic (BAR WC),
        //    Streaming (HOST_CACHED WB), and Process RAM (WB).
        println!("### 2. Copy throughput (GB/s, median of 9 trials, includes `sfence`)");
        println!();
        let bench_region = |label: &str, dst_ptr: *mut u8, max_size: usize| {
            println!("#### {label}");
            println!();
            print!("| Size |");
            for k in &kinds {
                print!(" {} |", k.name());
            }
            println!();
            print!("|---|");
            for _ in &kinds {
                print!("---:|");
            }
            println!();
            for &size in &SIZES {
                if size > max_size {
                    continue;
                }
                // Aim for ~128 MiB per trial (at least 4 copies for 64 MiB, up to 2048 for 16 KiB).
                let reps = ((128 << 20) / size).clamp(3, 2048);
                print!("| {} |", format_size(size));
                for &kind in &kinds {
                    // Warm up.
                    for _ in 0..2 {
                        // SAFETY: disjoint buffers up to `max_size`.
                        unsafe { run_copy(kind, dst_ptr, src_base, size, true) };
                    }
                    let mut samples = [0.0f64; 9];
                    for slot in &mut samples {
                        let t0 = Instant::now();
                        for _ in 0..reps {
                            // SAFETY: disjoint buffers up to `max_size`.
                            unsafe { run_copy(kind, dst_ptr, src_base, size, true) };
                        }
                        let elapsed = t0.elapsed().as_secs_f64();
                        *slot = (size as f64 * reps as f64) / elapsed / 1e9;
                    }
                    let med = median(&mut samples);
                    print!(" {med:.2} |");
                }
                println!();
            }
            println!();
        };

        // Create GPU command buffer & device target early so we can also wake PCIe / force
        // VRAM residency on `Dynamic` (BAR) before timing CPU writes.
        let d = device.raw();
        let (device_buf, device_alloc) = allocator
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(MAX_BYTES as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST | vk::BufferUsageFlags::TRANSFER_SRC),
                MemoryLocation::Device,
            )
            .unwrap();
        let (rb_buf, mut rb_alloc) = allocator
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(MAX_BYTES as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_DST),
                MemoryLocation::Readback,
            )
            .unwrap();
        // SAFETY: plain Vulkan command pool/buffer/query setup.
        let (pool, cmd, queries) = unsafe {
            let pool = d
                .create_command_pool(
                    &vk::CommandPoolCreateInfo::default()
                        .flags(vk::CommandPoolCreateFlags::RESET_COMMAND_BUFFER)
                        .queue_family_index(device.graphics.family),
                    None,
                )
                .unwrap();
            let cmd = d
                .allocate_command_buffers(
                    &vk::CommandBufferAllocateInfo::default()
                        .command_pool(pool)
                        .command_buffer_count(1),
                )
                .unwrap()[0];
            let queries = d
                .create_query_pool(
                    &vk::QueryPoolCreateInfo::default()
                        .query_type(vk::QueryType::TIMESTAMP)
                        .query_count(2),
                    None,
                )
                .unwrap();
            (pool, cmd, queries)
        };

        let (upload_buf, mut upload_alloc) = allocator
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(MAX_BYTES as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                MemoryLocation::Upload,
            )
            .unwrap();
        let upload_ptr = upload_alloc.mapped_slice_mut().unwrap().as_mut_ptr();
        bench_region("Upload (WC host staging)", upload_ptr, MAX_BYTES);

        let (dynamic_buf, mut dynamic_alloc) = allocator
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(MAX_BYTES as u64)
                    .usage(
                        vk::BufferUsageFlags::TRANSFER_SRC
                            | vk::BufferUsageFlags::TRANSFER_DST
                            | vk::BufferUsageFlags::STORAGE_BUFFER,
                    ),
                MemoryLocation::Dynamic,
            )
            .unwrap();
        let dynamic_ptr = dynamic_alloc.mapped_slice_mut().unwrap().as_mut_ptr();
        // Force WDDM VRAM residency & wake PCIe Gen4 link before measuring `Dynamic` BAR writes.
        // SAFETY: GPU idle; copies 64 MiB from device_buf to dynamic_buf so WDDM pins it in VRAM.
        unsafe {
            d.begin_command_buffer(
                cmd,
                &vk::CommandBufferBeginInfo::default()
                    .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
            )
            .unwrap();
            d.cmd_copy_buffer(
                cmd,
                device_buf,
                dynamic_buf,
                &[vk::BufferCopy::default().size(MAX_BYTES as u64)],
            );
            d.end_command_buffer(cmd).unwrap();
            let infos = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
            d.queue_submit2(
                device.graphics.raw,
                &[vk::SubmitInfo2::default().command_buffer_infos(&infos)],
                vk::Fence::null(),
            )
            .unwrap();
            device.wait_idle().unwrap();
        }
        bench_region(
            "Dynamic (BAR / device-local WC, VRAM-resident)",
            dynamic_ptr,
            MAX_BYTES,
        );

        let (stream_buf, mut stream_alloc) = allocator
            .create_buffer(
                &vk::BufferCreateInfo::default()
                    .size(MAX_BYTES as u64)
                    .usage(vk::BufferUsageFlags::TRANSFER_SRC),
                MemoryLocation::Streaming,
            )
            .unwrap();
        let stream_ptr = stream_alloc.mapped_slice_mut().unwrap().as_mut_ptr();
        bench_region("Streaming (HOST_CACHED WB)", stream_ptr, MAX_BYTES);

        let mut ram_dst_vec = alloc_aligned(MAX_BYTES + 64);
        let ram_dst_ptr = aligned_ptr(&mut ram_dst_vec);
        bench_region("Process RAM (WB)", ram_dst_ptr, MAX_BYTES);

        // 3. Explicit `_mm_sfence()` cost (per-copy vs batched once per 64 copies).
        println!("### 3. `sfence` overhead (`avx2_nt`: per-copy `sfence` vs batched `sfence`)");
        println!();
        println!(
            "| Memory | Size | per-copy `sfence` (µs) | batched `sfence` (µs) | delta (µs / copy) |"
        );
        println!("|---|---|---:|---:|---:|");
        if CopyKind::Avx2Nt.supported() {
            for (mem_name, dst_ptr) in [("Upload (WC)", upload_ptr), ("Streaming (WB)", stream_ptr)]
            {
                for &size in &[16 << 10, 64 << 10, 256 << 10, 1 << 20, 4 << 20, 16 << 20] {
                    let reps = ((64 << 20) / size).clamp(8, 1024);
                    let mut per_copy = [0.0f64; 7];
                    let mut batched = [0.0f64; 7];
                    for t in 0..7 {
                        let t0 = Instant::now();
                        for _ in 0..reps {
                            // SAFETY: disjoint buffers.
                            unsafe { copy_avx2_nt(dst_ptr, src_base, size, true) };
                        }
                        per_copy[t] = t0.elapsed().as_secs_f64() * 1e6 / reps as f64;

                        let t1 = Instant::now();
                        for _ in 0..reps {
                            // SAFETY: disjoint buffers.
                            unsafe { copy_avx2_nt(dst_ptr, src_base, size, false) };
                        }
                        // SAFETY: single fence after batch.
                        unsafe { _mm_sfence() };
                        batched[t] = t1.elapsed().as_secs_f64() * 1e6 / reps as f64;
                    }
                    let m_per = median(&mut per_copy);
                    let m_bat = median(&mut batched);
                    println!(
                        "| {mem_name} | {} | {m_per:.3} | {m_bat:.3} | {:+.3} |",
                        format_size(size),
                        m_per - m_bat
                    );
                }
            }
        } else {
            println!("| N/A | N/A | N/A | N/A | N/A |");
        }
        println!();

        // 4. Immediate CPU read-back penalty on HOST_CACHED WB memory (why NT stores hurt
        //    reused data such as zstd output or decoded mesh staging).
        println!("### 4. Immediate CPU read-back after write on `Streaming` (HOST_CACHED WB)");
        println!();
        println!(
            "| Size | `memcpy` write+read (µs) | `sse2_nt` write+read (µs) | `avx2_nt` write+read (µs) | read-back slowdown (`avx2_nt`/`memcpy`) |"
        );
        println!("|---|---:|---:|---:|---:|");
        let sum_lines = |ptr: *const u8, len: usize| -> u64 {
            let mut acc = 0u64;
            let mut off = 0;
            while off < len {
                // SAFETY: `off < len`.
                acc = acc.wrapping_add(u64::from(unsafe { *ptr.add(off) }));
                off += 64;
            }
            black_box(acc)
        };
        for &size in &[
            16 << 10,
            64 << 10,
            256 << 10,
            1 << 20,
            2 << 20,
            4 << 20,
            16 << 20,
        ] {
            let reps = ((32 << 20) / size).clamp(4, 256);
            let measure = |kind: CopyKind| -> f64 {
                let mut s = [0.0f64; 7];
                for slot in &mut s {
                    let t0 = Instant::now();
                    for _ in 0..reps {
                        // SAFETY: disjoint buffers.
                        unsafe { run_copy(kind, stream_ptr, src_base, size, true) };
                        sum_lines(stream_ptr, size);
                    }
                    *slot = t0.elapsed().as_secs_f64() * 1e6 / reps as f64;
                }
                median(&mut s)
            };
            let t_mc = measure(CopyKind::Memcpy);
            let t_s2 = measure(CopyKind::Sse2Nt);
            let t_a2 = CopyKind::Avx2Nt
                .supported()
                .then(|| measure(CopyKind::Avx2Nt));
            let a2_str = t_a2.map_or_else(|| String::from("N/A"), |v| format!("{v:.2}"));
            let ratio_str =
                t_a2.map_or_else(|| String::from("N/A"), |v| format!("{:.2}x", v / t_mc));
            println!(
                "| {} | {t_mc:.2} | {t_s2:.2} | {a2_str} | {ratio_str} |",
                format_size(size),
            );
        }
        println!();

        // 5. Hot working-set cache pollution (Zen 4: L2 = 1 MiB/core, L3 = 32 MiB/CCD,
        //    L2 DTLB = 3,072 × 4 KiB = 12 MiB -> 8 MiB L3 ring avoids TLB thrash).
        println!("### 5. Cache pollution: hot working-set pointer-chase latency after copy");
        println!();
        let l2_ring = ChaseRing::new(512 << 10);
        let l3_ring = ChaseRing::new(8 << 20);
        for (ws_name, ring, steps) in [
            ("L2 hot set (512 KiB)", &l2_ring, l2_ring.lines * 2),
            (
                "L3 hot set (8 MiB, within 3072-entry DTLB)",
                &l3_ring,
                l3_ring.lines,
            ),
        ] {
            // Warm up CPU frequency and cache lines thoroughly before measuring baseline.
            for _ in 0..4 {
                black_box(ring.walk(steps));
            }
            let mut base_samples = [0.0f64; 9];
            for slot in &mut base_samples {
                let t0 = Instant::now();
                black_box(ring.walk(steps));
                *slot = t0.elapsed().as_secs_f64() * 1e9 / steps as f64;
            }
            let base_ns = median(&mut base_samples);
            println!("#### {ws_name} (baseline: {base_ns:.2} ns/line)");
            println!();
            println!(
                "| Memory | Copy Size | `memcpy` (ns/line) | `sse2_nt` (ns/line) | `avx2_nt` (ns/line) | `avx2_nt_nta` (ns/line) | `avx2_nt_nta` vs `memcpy` |"
            );
            println!("|---|---|---:|---:|---:|---:|---:|");
            for (mem_name, dst_ptr) in [
                ("Upload (WC)", upload_ptr),
                ("Dynamic (BAR WC)", dynamic_ptr),
                ("Streaming (WB)", stream_ptr),
            ] {
                for &copy_size in &[1 << 20, 4 << 20, 16 << 20, 32 << 20] {
                    let test_kind = |kind: CopyKind| -> f64 {
                        let mut samples = [0.0f64; 7];
                        for slot in &mut samples {
                            // Prime working set in cache.
                            black_box(ring.walk(ring.lines));
                            // Perform the upload copy.
                            // SAFETY: disjoint buffers.
                            unsafe { run_copy(kind, dst_ptr, src_base, copy_size, true) };
                            // Immediately measure hot working-set traversal latency.
                            let t0 = Instant::now();
                            black_box(ring.walk(steps));
                            *slot = t0.elapsed().as_secs_f64() * 1e9 / steps as f64;
                        }
                        median(&mut samples)
                    };
                    let mc = test_kind(CopyKind::Memcpy);
                    let s2 = test_kind(CopyKind::Sse2Nt);
                    let a2 = CopyKind::Avx2Nt
                        .supported()
                        .then(|| test_kind(CopyKind::Avx2Nt));
                    let nta = CopyKind::Avx2NtNta
                        .supported()
                        .then(|| test_kind(CopyKind::Avx2NtNta));
                    let a2_str = a2.map_or_else(|| String::from("N/A"), |v| format!("{v:.2}"));
                    let nta_str = nta.map_or_else(|| String::from("N/A"), |v| format!("{v:.2}"));
                    let delta_str = nta.map_or_else(
                        || String::from("N/A"),
                        |v| format!("{:+.1}%", (v - mc) / mc * 100.0),
                    );
                    println!(
                        "| {mem_name} | {} | {mc:.2} | {s2:.2} | {a2_str} | {nta_str} | {delta_str} |",
                        format_size(copy_size)
                    );
                }
            }
            println!();
        }

        // 6. GPU transfer verification (`vkCmdCopyBuffer` from Upload WC & Streaming WB
        //    after `memcpy` vs `avx2_nt`).
        println!("### 6. GPU `vkCmdCopyBuffer` throughput (64 MiB -> Device, Vulkan timestamps)");
        println!();
        println!("| Memory | CPU write | GPU copy (GB/s) | Readback verified |");
        println!("|---|---|---:|---|");
        let period = f64::from(device.adapter().limits.timestamp_period);
        let mut gpu_copy = |mem_name: &str,
                            src_buf: vk::Buffer,
                            dst_ptr: *mut u8,
                            kind: CopyKind| {
            // SAFETY: disjoint 64 MiB buffers.
            unsafe { run_copy(kind, dst_ptr, src_base, MAX_BYTES, true) };
            let mut gbps_samples = [0.0f64; 5];
            for slot in &mut gbps_samples {
                // SAFETY: recording & waiting idle on graphics queue.
                unsafe {
                    d.begin_command_buffer(
                        cmd,
                        &vk::CommandBufferBeginInfo::default()
                            .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                    )
                    .unwrap();
                    d.cmd_reset_query_pool(cmd, queries, 0, 2);
                    d.cmd_write_timestamp2(cmd, vk::PipelineStageFlags2::NONE, queries, 0);
                    d.cmd_copy_buffer(
                        cmd,
                        src_buf,
                        device_buf,
                        &[vk::BufferCopy::default().size(MAX_BYTES as u64)],
                    );
                    d.cmd_write_timestamp2(cmd, vk::PipelineStageFlags2::ALL_COMMANDS, queries, 1);
                    d.end_command_buffer(cmd).unwrap();
                    let infos = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
                    d.queue_submit2(
                        device.graphics.raw,
                        &[vk::SubmitInfo2::default().command_buffer_infos(&infos)],
                        vk::Fence::null(),
                    )
                    .unwrap();
                    device.wait_idle().unwrap();
                    let mut stamps = [0u64; 2];
                    d.get_query_pool_results(
                        queries,
                        0,
                        &mut stamps,
                        vk::QueryResultFlags::TYPE_64 | vk::QueryResultFlags::WAIT,
                    )
                    .unwrap();
                    let secs = (stamps[1] - stamps[0]) as f64 * period * 1e-9;
                    *slot = MAX_BYTES as f64 / secs / 1e9;
                }
            }
            // Verify full 64 MiB readback from device buffer matches source byte-for-byte.
            // SAFETY: GPU idle.
            unsafe {
                d.begin_command_buffer(
                    cmd,
                    &vk::CommandBufferBeginInfo::default()
                        .flags(vk::CommandBufferUsageFlags::ONE_TIME_SUBMIT),
                )
                .unwrap();
                d.cmd_copy_buffer(
                    cmd,
                    device_buf,
                    rb_buf,
                    &[vk::BufferCopy::default().size(MAX_BYTES as u64)],
                );
                d.end_command_buffer(cmd).unwrap();
                let infos = [vk::CommandBufferSubmitInfo::default().command_buffer(cmd)];
                d.queue_submit2(
                    device.graphics.raw,
                    &[vk::SubmitInfo2::default().command_buffer_infos(&infos)],
                    vk::Fence::null(),
                )
                .unwrap();
                device.wait_idle().unwrap();
            }
            let rb = rb_alloc.mapped_slice_mut().unwrap();
            // SAFETY: `src_base` holds `MAX_BYTES` bytes.
            let exp = unsafe { core::slice::from_raw_parts(src_base, MAX_BYTES) };
            let ok = &rb[..MAX_BYTES] == exp;
            assert!(ok, "GPU readback mismatch for {mem_name} / {}", kind.name());
            let med = median(&mut gbps_samples);
            println!(
                "| {mem_name} | {} | {med:.2} | exact (64 MiB) |",
                kind.name()
            );
        };
        gpu_copy("Upload (WC)", upload_buf, upload_ptr, CopyKind::Memcpy);
        if CopyKind::Avx2Nt.supported() {
            gpu_copy("Upload (WC)", upload_buf, upload_ptr, CopyKind::Avx2Nt);
        }
        gpu_copy("Streaming (WB)", stream_buf, stream_ptr, CopyKind::Memcpy);
        if CopyKind::Avx2Nt.supported() {
            gpu_copy("Streaming (WB)", stream_buf, stream_ptr, CopyKind::Avx2Nt);
        }
        println!();

        // 7. Software video (`rav1d`) `PlaneUpload::stage` microbenchmark:
        //    1080p8 (3.11 MB) and 4K10 (24.88 MB) into Upload (WC) vs Streaming (WB).
        println!("### 7. Software video `PlaneUpload::stage` (luma copy + Cb/Cr interleave)");
        println!();
        println!(
            "| Profile | Memory | Scalar (current) µs | AVX2 temporal µs | AVX2 NT µs | L2 chase after scalar (ns) | L2 chase after AVX2 NT (ns) |"
        );
        println!("|---|---|---:|---:|---:|---:|---:|");
        for (profile, w, h, sample) in [
            ("1080p 8-bit (3.11 MiB)", 1920usize, 1080usize, 1usize),
            ("4K 10-bit (24.88 MiB)", 3840usize, 2160usize, 2usize),
        ] {
            let luma_stride = (w * sample + 64).next_multiple_of(64);
            let (cw, ch) = (w / 2, h / 2);
            let chroma_stride = (cw * sample + 64).next_multiple_of(64);
            let luma = alloc_aligned(luma_stride * h);
            let cb = alloc_aligned(chroma_stride * ch);
            let cr = alloc_aligned(chroma_stride * ch);
            let chroma_offset = (w * h * sample).next_multiple_of(64);
            let total_video = chroma_offset + cw * ch * 2 * sample;

            let planes = VideoPlanes {
                luma: &luma,
                luma_stride,
                cb: &cb,
                cb_stride: chroma_stride,
                cr: &cr,
                cr_stride: chroma_stride,
                w,
                h,
                sample,
                chroma_offset,
            };

            // Verify AVX2 scalar parity first when AVX2 is supported.
            let has_avx2 = CopyKind::Avx2Temporal.supported() && CopyKind::Avx2Nt.supported();
            let mut ref_out = vec![0u8; total_video];
            stage_video_scalar(&mut ref_out, &planes);
            if has_avx2 {
                let mut avx_out = vec![0u8; total_video];
                stage_video_avx2(&mut avx_out, &planes, true);
                assert_eq!(
                    ref_out, avx_out,
                    "AVX2 video staging parity mismatch ({profile})"
                );
            }

            for (mem_name, dst_ptr) in [("Upload (WC)", upload_ptr), ("Streaming (WB)", stream_ptr)]
            {
                // SAFETY: `total_video <= MAX_BYTES`.
                let dst = unsafe { core::slice::from_raw_parts_mut(dst_ptr, total_video) };
                let reps = if total_video > (8 << 20) { 6 } else { 30 };

                let mut s_scalar = [0.0f64; 7];
                let mut s_avx_t = [0.0f64; 7];
                let mut s_avx_nt = [0.0f64; 7];
                for t in 0..7 {
                    let t0 = Instant::now();
                    for _ in 0..reps {
                        stage_video_scalar(dst, &planes);
                    }
                    s_scalar[t] = t0.elapsed().as_secs_f64() * 1e6 / reps as f64;

                    if has_avx2 {
                        let t1 = Instant::now();
                        for _ in 0..reps {
                            stage_video_avx2(dst, &planes, false);
                        }
                        s_avx_t[t] = t1.elapsed().as_secs_f64() * 1e6 / reps as f64;

                        let t2 = Instant::now();
                        for _ in 0..reps {
                            stage_video_avx2(dst, &planes, true);
                        }
                        s_avx_nt[t] = t2.elapsed().as_secs_f64() * 1e6 / reps as f64;
                    }
                }

                // Hot L2 working-set chase immediately after staging 1 video frame.
                let mut chase_sc = [0.0f64; 7];
                let mut chase_nt = [0.0f64; 7];
                for t in 0..7 {
                    black_box(l2_ring.walk(l2_ring.lines));
                    stage_video_scalar(dst, &planes);
                    let tc = Instant::now();
                    black_box(l2_ring.walk(l2_ring.lines * 2));
                    chase_sc[t] = tc.elapsed().as_secs_f64() * 1e9 / (l2_ring.lines * 2) as f64;

                    if has_avx2 {
                        black_box(l2_ring.walk(l2_ring.lines));
                        stage_video_avx2(dst, &planes, true);
                        let tc2 = Instant::now();
                        black_box(l2_ring.walk(l2_ring.lines * 2));
                        chase_nt[t] =
                            tc2.elapsed().as_secs_f64() * 1e9 / (l2_ring.lines * 2) as f64;
                    }
                }

                let avx_t_str = if has_avx2 {
                    format!("{:.1}", median(&mut s_avx_t))
                } else {
                    String::from("N/A")
                };
                let avx_nt_str = if has_avx2 {
                    format!("{:.1}", median(&mut s_avx_nt))
                } else {
                    String::from("N/A")
                };
                let chase_nt_str = if has_avx2 {
                    format!("{:.2}", median(&mut chase_nt))
                } else {
                    String::from("N/A")
                };
                println!(
                    "| {profile} | {mem_name} | {:.1} | {avx_t_str} | {avx_nt_str} | {:.2} | {chase_nt_str} |",
                    median(&mut s_scalar),
                    median(&mut chase_sc),
                );
            }
        }

        // Cleanup.
        // SAFETY: GPU idle; all objects belong to this device/allocator.
        unsafe {
            d.destroy_query_pool(queries, None);
            d.destroy_command_pool(pool, None);
            allocator.destroy_buffer(rb_buf, rb_alloc);
            allocator.destroy_buffer(device_buf, device_alloc);
            allocator.destroy_buffer(stream_buf, stream_alloc);
            allocator.destroy_buffer(dynamic_buf, dynamic_alloc);
            allocator.destroy_buffer(upload_buf, upload_alloc);
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn main() {
    x86::run();
}
