# Third-party notices

Every third-party dependency, vendored source file, or adapted piece of code is listed
here with its license (CLAUDE.md §15). Update this file in the same commit that adds
the dependency.

## Rust crates (runtime dependencies)

| Crate | License | Used for |
|---|---|---|
| windows-sys 0.61 (+ windows-link 0.2) | MIT OR Apache-2.0 | Win32 bindings in `engine_platform` (ADR 0004); loading and signature checks of the Streamline DLLs in `engine_dlss` (ADR 0063); Winsock, IP Helper and CNG (AES-GCM, random numbers) in `engine_net_transport` (ADR 0070) |
| ash 0.38 | MIT OR Apache-2.0 | Vulkan bindings in `engine_rhi` (ADR 0006) |
| libloading 0.8 (+ cfg-if 1) | ISC (cfg-if: MIT OR Apache-2.0) | loads the Vulkan loader at run time (dependency of ash) |
| glam 0.33 | MIT OR Apache-2.0 | vectors, matrices, quaternions in `engine_core::math` (ADR 0012) |
| mimalloc 0.1.52 + libmimalloc-sys 0.1.49 (© Octavian Oncescu) | MIT | the global allocator's Rust bindings in `engine_core::alloc` (ADR 0086) |
| mimalloc 2.3.2 (© Microsoft Corporation, Daan Leijen; vendored inside libmimalloc-sys, built by cc) | MIT | the global allocator (ADR 0086) |
| twox-hash 2.1.5 (© 2015 Jake Goulding; a Rust implementation of xxHash's XXH3 specification) | MIT | XXH3-128, the content hash of cache keys in `engine_core::hash` (ADR 0113) |
| bytemuck 1.25 | Zlib OR Apache-2.0 OR MIT | plain-data proofs for ECS components that are snapshotted and hashed byte-wise (ADR 0017) |
| linkme 0.3.37 | MIT OR Apache-2.0 | the list of reflected component and resource types the linker collects in `engine_ecs` (ADR 0104): saves find a type by name |
| harfrust 0.13.3 (+ bitflags 2, once_cell 1, smallvec 1) | MIT (the others MIT OR Apache-2.0) | text shaping in `engine_text` (ADR 0025) |
| mlua 0.12.1 + mlua-sys 0.12 (+ bstr, either, num-traits, parking_lot, rustc-hash) | MIT (the others MIT OR Apache-2.0, bstr MIT OR Apache-2.0) | Luau VM bindings in `engine_script` (ADR 0032) |
| Luau 0.736 (© Roblox Corporation, via luau0-src 0.21, vendored C++ sources built by cc) | MIT | the scripting language and its native code generator (ADR 0032) |
| gltf 1.4.1 + gltf-json + gltf-derive (+ serde, serde_json, byteorder, lazy_static, inflections, itoa, memchr, zmij) | MIT OR Apache-2.0 (byteorder and memchr Unlicense OR MIT; inflections, zmij MIT) | glTF 2.0 parsing in `engine_assets` (ADR 0033) |
| png 0.18.1 (+ fdeflate 0.3, flate2 1.1, miniz_oxide 0.8 and 0.9, crc32fast 1.5, simd-adler32 0.3, adler2 2) | MIT OR Apache-2.0 (miniz_oxide MIT OR Zlib OR Apache-2.0; simd-adler32 MIT; adler2 0BSD OR MIT OR Apache-2.0) | PNG decoding of textures in `engine_assets` (ADR 0040) |
| zune-jpeg 0.5.15 (+ zune-core 0.5) | MIT OR Apache-2.0 OR Zlib | JPEG decoding of textures in `engine_assets` (ADR 0040) |
| block_compression 0.10.0 (© Nils Hasenbanck; a port of Intel's ISPC Texture Compressor, © Intel Corporation) | MIT | BC7 and BC5 texture compression in `engine_assets` (ADR 0041), BC6H for HDR panoramas (ADR 0083) |
| half 2.7.1 (+ zerocopy 0.8.62) | MIT OR Apache-2.0 (zerocopy BSD-2-Clause OR Apache-2.0 OR MIT) | half floats for BC6H compression (block_compression's `bc6h` feature) in `engine_assets` (ADR 0083) |
| exr 1.74.0 (+ bit_field 0.10, lebe 0.5, zune-inflate 0.2) | BSD-3-Clause (lebe BSD-3-Clause; bit_field MIT OR Apache-2.0; zune-inflate MIT OR Apache-2.0 OR Zlib) | OpenEXR panoramas in `engine_assets` (ADR 0083) |
| skrifa 0.46 (+ read-fonts 0.43, font-types 0.12) | MIT OR Apache-2.0 | font tables, metrics, charmap and glyph outlines in `engine_text` |
| unicode-bidi 0.3.18 (© 2015 The Servo Project Developers) | MIT OR Apache-2.0 | UAX #9's character data (bidirectional classes and bracket pairs, Unicode 16) in `engine_text`, whose algorithm is adapted (below, Adapted code; ADR 0102) |
| unicode-linebreak 0.1.5 | MIT OR Apache-2.0 | UAX #14 line break opportunities in `engine_text` |
| icu_plurals 2.3.0, icu_decimal 2.3.0, icu_locale 2.3.1 (+ fixed_decimal 0.7.2, icu_collections, icu_locale_core, icu_locale_fallback, icu_provider, their `_data` crates with CLDR 48.2, litemap, potential_utf, tinystr, writeable, yoke, zerofrom, zerotrie, zerovec, stable_deref_trait, utf8_iter) | Unicode-3.0 (stable_deref_trait and utf8_iter: MIT OR Apache-2.0) | ICU4X: CLDR plural rules, decimal formatting and locale fallback in `engine_loc` (ADR 0102) |
| fluent-syntax 0.12.0 (+ memchr 2, thiserror 2) | Apache-2.0 OR MIT | Fluent's parser in `engine_loc`'s compiler (`ofeliaengine loc`, the player's live `loc/` folders; ADR 0102) |
| unicode-script 0.5.8 | MIT OR Apache-2.0 | script itemization in `engine_text` |
| meshopt 0.6.2 (+ bitflags 2, float-cmp 0.10, num-traits 0.2, thiserror 2 + thiserror-impl) | MIT OR Apache-2.0 (float-cmp MIT) | mesh simplification for detail levels in `engine_assets` (ADR 0053) |
| ron 0.12.2 (+ typeid 1.0.3; bitflags, once_cell, serde, unicode-ident already in the tree) | MIT OR Apache-2.0 | material files (`*.material.ron`) in `engine_assets` (ADR 0092) |
| zstd 0.14.3 (+ zstd-safe 8.2, zstd-sys 2.1.2) | MIT (zstd-safe, zstd-sys MIT OR Apache-2.0) | compression of pack entries in `engine_assets` (ADR 0056) |
| zstd 1.5.7 (© Meta Platforms, Inc. and affiliates; vendored inside zstd-sys, built by cc) | BSD-3-Clause | the compression library behind the `zstd` crates |
| meshoptimizer 0.25 (© Arseny Kapoulkine; vendored inside meshopt, built by cc) | MIT | the simplifier and vertex cache optimizer behind meshopt |
| lewton 0.10.2 (+ tinyvec 1.13, byteorder 1.5) | MIT OR Apache-2.0 (tinyvec Zlib OR Apache-2.0 OR MIT; byteorder Unlicense OR MIT) | Ogg Vorbis decoding in `engine_audio_decode` (ADR 0051) |
| ogg 0.8.0 | BSD-3-Clause | Ogg pages of Opus files in `engine_audio_decode` (ADR 0051) |
| claxon 0.4.3 | Apache-2.0 | FLAC decoding in `engine_audio_decode` (ADR 0051) |
| thiserror 2.0 (+ thiserror-impl at compile time; already in the tree through meshopt and minidumper) | MIT OR Apache-2.0 | error types of `engine_net_transport` (CLAUDE.md §15: `thiserror` in libraries; ADR 0070) |
| log 0.4.34 | MIT OR Apache-2.0 | the logging facade `engine_log` implements (ADR 0061) |
| crash-handler 0.8.1 + crash-context 0.8 (© Embark Studios; + parking_lot 0.12, lock_api, parking_lot_core, scopeguard, smallvec, libc, cfg-if) | MIT OR Apache-2.0 (crash-context MIT) | hooks the process's crash paths in `engine_crash` (ADR 0061) |
| minidumper 0.11.0 + minidump-writer 0.13.0 + minidump-common 0.26 (© Embark Studios; + polling 3, concurrent-queue, crossbeam-utils, pin-project-lite, scroll 0.12 + scroll_derive, goblin 0.9, plain, error-graph, failspot, debugid, uuid, range-map, num-traits, bitflags, serde, serde_json, itoa, memchr, zmij, thiserror 2, windows-sys 0.61) | MIT OR Apache-2.0 (minidump-writer, minidump-common, scroll, goblin, error-graph, failspot, crash-context, zmij MIT; debugid Apache-2.0; memchr Unlicense OR MIT) | the crash monitor process and its minidumps in `engine_crash` (ADR 0061) |
| rav1d 1.1.0 (© 2018-2019 VideoLAN and dav1d authors; © 2023-2024 VideoLAN, dav1d authors and Internet Security Research Group; its x86 assembly built by nasm) (+ atomig 0.4, assert_matches 1.5, raw-cpuid 11, strum 0.26, to_method 1.1, zerocopy 0.7.35; bitflags, cfg-if, libc, parking_lot already in the tree) | BSD-2-Clause (`COPYING` in the crate) (atomig, assert_matches MIT OR Apache-2.0; raw-cpuid, strum MIT; to_method CC0-1.0; zerocopy BSD-2-Clause OR Apache-2.0 OR MIT) | AV1 decoding on the CPU in `engine_video` (the `software` feature): the fallback without the GPU's decoder and the reference of the tests (ADR 0100) |

Only compiled into builds with an `engine_profiler/tracy*` feature (`cargo profiling`):

| Crate | License | Used for |
|---|---|---|
| tracy-client 0.19 | MIT OR Apache-2.0 | Rust API of the Tracy client (ADR 0003) |
| tracy-client-sys 0.30 | (MIT OR Apache-2.0) AND BSD-3-Clause | builds the bundled Tracy 0.14.1 client (C++, BSD-3-Clause, © Bartosz Taudul) |
| windows-targets 0.53 and `windows_*` 0.53 | MIT OR Apache-2.0 | Windows import libraries used by tracy-client-sys |

## Vendored sources (`third_party/`)

| Project | Version | License | Used for |
|---|---|---|---|
| Jolt Physics (© 2021 Jorrit Rouwe) | v5.7.0 | MIT | reference physics backend `engine_physics_jolt` (ADR 0018); `CharacterMotor` (`engine_physics`) adapts the velocity logic of its `CharacterVirtualTest` sample (ADR 0066) |
| JoltC (© Amer Koleci and contributors) | commit 886e088675ba | MIT | C API over Jolt, bound by `engine_physics_jolt`. Local 5.7 compatibility changes in `src/joltc.cpp` (see `third_party/README.md`) |
| Box2D (© 2022 Erin Catto) | v3.2.0 | MIT | 2D physics, `engine_physics2d` (ADR 0028); the mover loop in `csrc/shim.c` adapts its `samples/sample_character.cpp` (ADR 0066) |
| Recast & Detour (© 2009 Mikko Mononen) | commit 9f4ce64458df (after v1.6.0) | Zlib (`third_party/recastnavigation/License.txt`) | navigation meshes and their queries, `engine_nav` (ADR 0103); the tile bake in `csrc/shim.cpp` follows its `RecastDemo/Source/Sample_TileMesh.cpp` |
| libopus (© 2001-2023 Xiph.Org, Skype Limited, Octasic, Jean-Marc Valin, Timothy B. Terriberry, CSIRO, Gregory Maxwell, Mark Borgerding, Erik de Castro Lopo, Mozilla, Amazon) | 1.5.2 | BSD-3-Clause (`third_party/opus/COPYING`) | Opus decoding in `engine_audio_decode` (ADR 0051) |
| AMD FidelityFX SDK (© 2024 Advanced Micro Devices, Inc.; only the FSR 3.1 upscaler, frame interpolation, optical flow, Brixelizer, Brixelizer GI, the Vulkan backend and their shared code and GLSL) | v1.1.4, commit c6efa6bf7f20 (FSR 3.1.4, frame interpolation 1.1.3, optical flow 1.1.2, Brixelizer 1.0.0, Brixelizer GI 1.0.1) | MIT (`third_party/FidelityFX-SDK/LICENSE.txt`) | Built by `engine_ffx`: FSR 3.1 upscaling and frame generation's interpolation in `engine_fsr` (ADR 0060, ADR 0091), Brixelizer GI as probe GI's reference (ADR 0090); the SPIR-V in `crates/engine_ffx/shaders` is compiled from its GLSL. Modified: three fixes in Brixelizer's GLSL for AMD's Vulkan compiler (`third_party/README.md`, "Local modifications") |
| SMAA reference implementation (© 2013 Jorge Jimenez, Jose I. Echevarria, Belen Masia, Fernando Navarro, Diego Gutierrez; `SMAA.hlsl`, and the bytes of its `Textures/AreaTex.h` and `SearchTex.h` tables in `crates/engine_render/data/smaa_area.bin`, `smaa_search.bin`) | commit 71c806a838bd | MIT (`third_party/smaa/LICENSE.txt`) | SMAA 1x / S2x / T2x / 4x and MLAA after tone mapping in `engine_render::postaa` (ADR 0075); the SPIR-V in `crates/engine_render/shaders` (`smaa*.spv`, `mlaa.*.spv`) is compiled from it |
| Unicode's `BidiCharacterTest.txt` (© 2024 Unicode, Inc.): its header, the examples from UAX #9 and every 50th case, unchanged, in `crates/engine_text/tests/data/BidiCharacterTest-sample.txt` | Unicode 16.0.0 | Unicode License v3 (Unicode-3.0; the terms of use at https://www.unicode.org/terms_of_use.html) | the conformance test of `engine_text`'s bidirectional algorithm (ADR 0102) |
| Luau Analysis (© 2019-2025 Roblox Corporation; © 1994–2019 Lua.org, PUC-Rio for the VM headers: `third_party/luau-analysis/lua_LICENSE.txt`) | 0.736, commit c2ec0d4e5ca5 | MIT (`third_party/luau-analysis/LICENSE.txt`) | Luau's type checker and linter in the editor's code editor, `engine_luau_analysis` (ADR 0107 §6), linked against the Luau libraries of the same release that mlua-sys builds |
| Vulkan-Headers (© 2015-2023 The Khronos Group Inc.; `vulkan.h`, `vulkan_core.h`, `vk_platform.h`, `vk_video/`) | v1.4.350, commit 8864cdc896bb | Apache-2.0 OR MIT (`third_party/Vulkan-Headers/LICENSE.md`) | the C headers the FidelityFX SDK's Vulkan backend compiles against in `engine_fsr` |

## Fonts and icons

Every font and icon set the engine ships, unmodified, under `third_party/fonts/`, embedded
by `engine_text::fonts`. OFL-1.1 and CC BY 4.0 are allowed for fonts and icons only, on the
condition of this section (ADR 0036). License texts are next to each font.

| Font or icon set | Author | Version | License | Upstream | Used for |
|---|---|---|---|---|---|
| Noto Sans | © 2022 The Noto Project Authors | 2.015 | OFL-1.1 | https://github.com/notofonts/latin-greek-cyrillic | editor UI text (`NOTO_SANS`) |
| JetBrains Mono | © 2020 The JetBrains Mono Project Authors | 2.305 | OFL-1.1 | https://github.com/JetBrains/JetBrainsMono | code, console; arrows and symbols in the UI stack (`JETBRAINS_MONO`) |
| Go fonts (Regular, Bold, Mono) | © 2016 Bigelow & Holmes Inc., for the Go project | golang/image commit b06f1de3f490 | BSD-3-Clause | https://go.googlesource.com/image | test font of `engine_text` (`GO_*`) |
| Noto Sans Arabic | © 2022 The Noto Project Authors | 2.013 | OFL-1.1 | https://github.com/notofonts/arabic | right-to-left text in tests and golden images; a game's Arabic stack (`NOTO_SANS_ARABIC`) |
| Noto Sans Hebrew | © 2022 The Noto Project Authors | 3.001 | OFL-1.1 | https://github.com/notofonts/hebrew | right-to-left text in tests and golden images; a game's Hebrew stack (`NOTO_SANS_HEBREW`) |
| Symbols Nerd Font (the font and scripts) | © 2014 Ryan L McIntyre | Nerd Fonts 3.5.1 | MIT | https://github.com/ryanoasis/nerd-fonts | icons (`NERD_SYMBOLS`), with the sets below |
| ↳ Codicons | © Microsoft Corporation | 0.0.45 | CC BY 4.0 | https://github.com/microsoft/vscode-codicons | icons |
| ↳ Devicons | © the Devicon contributors | 2.17.0 | MIT | https://github.com/devicons/devicon | icons |
| ↳ extraglyphs (from Hack) | © Source Foundry authors | – | MIT | https://github.com/source-foundry/Hack | icons |
| ↳ Font Awesome | © Fonticons, Inc. | 6.5.1 | CC BY 4.0 (icons) | https://github.com/FortAwesome/Font-Awesome | icons |
| ↳ Font Awesome Extension | © Andre Gava | 0.0.3 | MIT | https://github.com/AndreLZGava/font-awesome-extension | icons |
| ↳ Font Logos | © Lukas W | 1.3.0 | Unlicense | https://github.com/lukas-w/font-logos | icons |
| ↳ Material Design Icons | © Pictogrammers | 2022-10-06 | Apache-2.0 | https://github.com/Templarian/MaterialDesign-Font | icons (play, pause, stop, folders) |
| ↳ Octicons | © GitHub Inc. | 18.3.0 | MIT | https://github.com/primer/octicons | icons |
| ↳ Seti-UI | © Jesse Weed | 0.8.1 | MIT | https://github.com/jesseweed/seti-ui | icons |
| ↳ Pomicons | © Gabriele Lana | 1.001 | OFL-1.1 | https://github.com/gabrielelana/pomicons | icons |
| ↳ Powerline Extra Symbols | © Ryan L McIntyre | 1.200 | MIT | https://github.com/ryanoasis/powerline-extra-symbols | icons |
| ↳ Powerline Symbols | © Kim Silkebækken and powerline contributors | 1.000 | MIT | https://github.com/powerline/powerline | icons |
| ↳ IEC Power Symbols | © Joe Loughry | 2015-02 | MIT | https://github.com/jloughry/Unicode | icons |
| ↳ Weather Icons | © Erik Flowers | 2.0.10 | OFL-1.1 | https://github.com/erikflowers/weather-icons | icons |

## Rust crates (build dependencies)

| Crate | License | Used for |
|---|---|---|
| cc 1.5 (+ find-msvc-tools, jobserver, libc, shlex) | MIT OR Apache-2.0 | compiles the vendored Jolt, JoltC, Box2D and FidelityFX SDK sources, and Luau (through luau0-src) |
| nasm-rs 0.3.2 | MIT OR Apache-2.0 | runs nasm on rav1d's x86 assembly (ADR 0100) |

## Rust crates (compile-time only: procedural macros)

| Crate | License | Used for |
|---|---|---|
| bytemuck_derive 1.12 (+ proc-macro2, quote, syn 3, unicode-ident) | Zlib OR Apache-2.0 OR MIT (the others MIT OR Apache-2.0; unicode-ident also Unicode-3.0) | `#[derive(Pod, Zeroable)]` with compile-time padding checks (ADR 0017) |
| linkme-impl 0.3.37 (+ syn 2) | MIT OR Apache-2.0 | `#[distributed_slice]` for linkme (ADR 0104) |
| num-derive 0.4, smart-default 0.7, serde_derive, thiserror-impl 2 (+ syn 2) | MIT OR Apache-2.0 (smart-default MIT) | derives inside minidump-writer (ADR 0061) |
| zerocopy-derive 0.8.62 | BSD-2-Clause OR Apache-2.0 OR MIT | derives inside zerocopy (through half, ADR 0083) |
| displaydoc 0.2.7, synstructure 0.14.0, yoke-derive, zerofrom-derive, zerovec-derive (+ syn 2) | MIT OR Apache-2.0 (synstructure MIT; the ICU4X derives Unicode-3.0) | derives inside ICU4X (ADR 0102) |
| atomig-macro 0.4, strum_macros 0.26.4 (+ heck 0.5, syn 2), zerocopy-derive 0.7.35, paste 1.0.15 | MIT OR Apache-2.0 (strum_macros MIT; zerocopy-derive BSD-2-Clause OR Apache-2.0 OR MIT) | derives and macros inside rav1d (ADR 0100); `paste` is archived (RUSTSEC-2024-0436, unmaintained, ignored in `deny.toml`) |

## Rust crates (dev-dependencies only, not shipped)

| Crate | License | Used for |
|---|---|---|
| rayon 1.12 (+ rayon-core, crossbeam-deque, crossbeam-epoch, crossbeam-utils, either) | MIT OR Apache-2.0 | baseline in `engine_core` job-system benchmarks (ADR 0002) |
| loom 0.7 (only with `--cfg loom`) | MIT | model checking of the lock-free queues in `engine_core::jobs` and the log ring in `engine_log` |
| gpu-allocator 0.28 (+ log, presser, thiserror, thiserror-impl, proc-macro2, quote, syn, unicode-ident) | MIT OR Apache-2.0 (unicode-ident also Unicode-3.0) | baseline in the `engine_rhi` memory allocator benchmark (ADR 0010) |

## Research harnesses (outside the workspace, never linked into the engine)

`bench/ecs-compare` (ADR 0017) builds these with its own `Cargo.lock`. All pass the
workspace `deny.toml` license allow-list (checked 2026-09-26).

| Crate | License | Used for |
|---|---|---|
| hecs 0.11.1 | MIT OR Apache-2.0 | ECS comparison |
| bevy_ecs 0.18.1 (and its bevy_* dependencies) | MIT OR Apache-2.0 | ECS comparison |
| flecs_ecs 0.2.2 (+ flecs_ecs_sys, bundled flecs C sources) | MIT | ECS comparison |

`bench/alloc-compare` (ADR 0086) builds these with its own `Cargo.lock`, to compare
global allocators on the engine's own work (checked 2026-10-11).

| Crate | License | Used for |
|---|---|---|
| mimalloc 0.1.52 + libmimalloc-sys 0.1.49 (mimalloc 2.3.2 and 3.3.2 C sources) | MIT | allocator comparison |
| snmalloc-rs 0.7.6 + snmalloc-sys 0.7.6 (snmalloc C++ sources, © Microsoft Corporation; built through cmake) | MIT | allocator comparison |

`bench/net-crypto` (ADR 0070) builds these with its own `Cargo.lock`, to compare packet
encryption against Windows CNG (the engine uses CNG):

| Crate | License | Used for |
|---|---|---|
| chacha20poly1305 0.11.0 (+ aead, chacha20, poly1305, cipher, universal-hash, inout, crypto-common, hybrid-array, typenum, cpufeatures, rand_core, block-buffer, cmov, ctutils) | Apache-2.0 OR MIT (typenum MIT OR Apache-2.0) | AEAD comparison |
| ring 0.17.14 (+ untrusted, cfg-if, getrandom 0.2, libc; build: cc, shlex, find-msvc-tools) | Apache-2.0 AND ISC (untrusted ISC; the others MIT OR Apache-2.0) | AEAD comparison |

`bench/texture-compress` (ADR 0041) builds these with its own `Cargo.lock`: block_compression
0.10.0 (MIT, above) and the engine's own crates.

`bench/text-compare` (ADR 0025) builds these with its own `Cargo.lock`:

| Crate | License | Used for |
|---|---|---|
| parley 0.11.1 (+ fontique, parlance, ICU4X crates and data) | Apache-2.0 OR MIT (ICU4X: Unicode-3.0) | text layout comparison |
| cosmic-text 0.19.0 (+ fontdb, swash, older harfrust and skrifa) | MIT OR Apache-2.0 | text layout comparison |

`bench/acl-compare` (ADR 0068) builds with its own `Cargo.lock`: the `cc` crate 1.x (MIT
OR Apache-2.0, already a build dependency above) and the engine's own crates. It compiles
a small C shim against clones of the Animation Compression Library 2.1.0 (Nicholas
Frechette, MIT) and Realtime Math 2.3.1 (Nicholas Frechette, MIT) that the user points
it at (`ACL_DIR`, `RTM_DIR`); neither is vendored, committed or linked into the engine.
`engine_anim`'s compression follows ACL's published approach (ideas only, no code
copied; `docs/research/animation.md`).

## Loaded at run time, not distributed

| Component | License | Used for |
|---|---|---|
| Slang compiler library (from the user's Vulkan SDK or `ENGINE_SLANG_LIBRARY`) | Apache-2.0 WITH LLVM-exception | shader compilation in the editor and tools (ADR 0008) |
| NVIDIA Streamline 2.x (`sl.interposer.dll`, `sl.common.dll`, `sl.dlss.dll`; for frame generation `sl.dlss_g.dll`, `sl.reflex.dll`, `sl.pcl.dll`, `NvLowLatencyVk.dll`) and NVIDIA DLSS (`nvngx_dlss.dll`, `nvngx_dlssg.dll`), supplied by the user or the game in `plugins/nvidia/` (never committed or shipped by the engine) | Streamline's code MIT; NVIDIA's signed binaries under the NVIDIA RTX SDKs License (distribution, notification and attribution terms bind whoever ships them, `docs/dev-guide/upscalers.md`) | DLSS Super Resolution in `engine_dlss` (ADR 0063); DLSS frame generation (ADR 0091) |

## Adapted code

Constants and formulas taken into our own code (no files copied).

| What | Where | Source | License |
|---|---|---|---|
| ACES 1.0 RRT + sRGB ODT fit (matrices and rational curve) by Stephen Hill | `engine_render/src/post.rs` (`ACES_IN`, `ACES_OUT`, `aces`), `engine_render/shaders/tonemap.slang` | MJP and David Neubelt, Baking Lab, `BakingLab/ACES.hlsl` | MIT (Copyright (c) 2016 MJP) |
| The ACES transforms that fit approximates | same | Academy Color Encoding System, A.M.P.A.S. | ACES license (below) |
| AgX inset/outset matrices for Rec.2020 and the polynomial sigmoid's coefficients | `engine_render/src/post.rs` (`AGX_IN`, `AGX_OUT`, `agx_sigmoid`), `engine_render/shaders/tonemap.slang` | Filament `filament/src/ToneMapper.cpp` (matrices from Blender's AgX via EaryChow/AgX_LUT_Gen, no license, accepted by the team, ADR 0048; sigmoid adapted from B. Wrensch's minimal AgX) | Apache-2.0 (Filament) |
| Color grading's chain (ADR 0094): the order of its operations; the white balance's white point moved from D65 along the daylight locus (x by 0.0214 or 0.066 per unit of temperature) and across it (y by 0.066 per unit of tint), adapted by von Kries in CIECAT16; the shadows / mid-tones / highlights weights (smoothsteps of luminance over DaVinci Resolve's tonal ranges); the ASC CDL and contrast around mid-grey in ACEScct. Modified: the locus offset so that 0, 0 is D65 itself, linear BT.709 instead of Rec.2020, our own vibrance | `engine_render/src/grading.rs`, `engine_render/shaders/grading.slang` | Filament `filament/src/details/ColorGrading.cpp`, `filament/include/filament/ColorGrading.h`, main as of 2026-10-15 | Apache-2.0 (Filament) |
| The Streamline ABI: structure layouts, GUIDs, enumeration values and function signatures of `sl.h`, `sl_consts.h`, `sl_core_api.h`, `sl_core_types.h`, `sl_dlss.h`, `sl_dlss_g.h`, `sl_reflex.h`, `sl_pcl.h`, `sl_helpers_vk.h`, `sl_result.h`, `sl_struct.h`, `sl_version.h` (v2.14.1), declared in Rust | `engine_dlss/src/sl.rs` | NVIDIA Streamline, github.com/NVIDIAGameWorks/Streamline | MIT (Copyright (c) 2022-2023 NVIDIA CORPORATION, below) |
| GTAO as structured by XeGTAO: the depth MIP filter, the main pass's slice and horizon math, the constants (radius × 1.457, falloff 0.615, MIP offset 3.3, the 0.03 floor, ÷ 1.5 before the blur), R2 + Hilbert noise, the edges and their 2-bit packing, the denoise weights | `engine_render/src/ao.rs`, `engine_render/shaders/ao.slang` | Intel XeGTAO, `XeGTAO.h`, `XeGTAO.hlsli` (after Jimenez et al., SIGGRAPH 2016) | MIT (Copyright (C) 2016-2021, Intel Corporation) |
| Sky and atmosphere after Hillaire 2020: the transmittance, multiple scattering, sky-view and aerial perspective tables' parameterizations and sizes, the ray march with per-step analytic integration, the multiple scattering approximation (64 directions, L₂ / (1 − f_ms)), the Cornette-Shanks phase function, Earth's parameters | `engine_render/src/atmosphere.rs`, `engine_render/shaders/atmosphere.slang`, `atmosphere_common.slang`, `engine_render/tests/atmosphere.rs` | Sébastien Hillaire, `sebh/UnrealEngineSkyAtmosphere` (`RenderSkyCommon.hlsl`, `RenderSkyRayMarching.hlsl`, `SkyAtmosphereCommon.cpp`), commit 183ead5bdacc | MIT (Copyright (c) 2020 Epic Games, Inc., below) |
| The transmittance table's parameterization and the atmosphere's parameters, which that reference takes from Bruneton's implementation | same | Eric Bruneton, `ebruneton/precomputed_atmospheric_scattering`, commit 34f14e745cff | BSD-3-Clause (Copyright (c) 2017 Eric Bruneton, below) |
| The hierarchical screen-space traversal: the initial advance, the advance against a texel's boundaries and the surface's plane, the level stepping, the 0.005-texel offset, the low-occupancy exit for glossy rays | `engine_render/shaders/reflections.slang` (`initial_advance`, `advance`, `hierarchical_march`) | AMD FidelityFX SSSR, `GPUOpen-Effects/FidelityFX-SSSR`, `ffx-sssr/ffx_sssr.h` (`FFX_SSSR_InitialAdvanceRay`, `FFX_SSSR_AdvanceRay`, `FFX_SSSR_HierarchicalRaymarch`), master as of 2026-10-01 | MIT (Copyright (c) 2021 Advanced Micro Devices, Inc., below) |
| FSR 1: EASU (`ffxFsrEasuFloat`, `fsrEasuSetFloat`, `fsrEasuTapFloat`, `ffxFsrPopulateEasuConstants`) and RCAS (`FsrRcasF`, `FsrRcasCon`, `FSR_RCAS_LIMIT`), their 32-bit paths and the approximate reciprocals they use, ported to Slang and Rust | `engine_render/shaders/fsr1.slang`, `engine_render/src/fsr1.rs` | AMD FidelityFX SDK v1.1.4, `sdk/include/FidelityFX/gpu/fsr1/ffx_fsr1.h`, `ffx_core_gpu_common.h` (vendored) | MIT (Copyright (C) 2024 Advanced Micro Devices, Inc., `third_party/FidelityFX-SDK/LICENSE.txt`) |
| The GPU radix sort's structure: per digit a count (a histogram column per thread), a chunked reduce, a one-workgroup scan, a scan add and a scatter whose local sort of 128 keys takes two 2-bit splits on packed 8-bit counters; 128 threads × 4 keys per block, at most 800 workgroups, the indirect setup (rewritten in Slang with buffer addresses) | `engine_render/shaders/sort.slang`, `engine_render/src/sort.rs` | AMD FidelityFX Parallel Sort, `GPUOpen-Effects/FidelityFX-ParallelSort`, `ffx-parallelsort/FFX_ParallelSort.h`, master as of 2026-10-10 | MIT (Copyright (c) 2020 Advanced Micro Devices, Inc., below) |
| LDR-FLIP: its constants, separable spatial and feature filters, colour transforms and error remapping, ported to Rust | `tests/golden/src/flip.rs` (test-only crate `engine_golden`) | NVIDIA `NVlabs/flip`, `src/cpp/FLIP.h` (Andersson et al., HPG 2020) | BSD-3-Clause (Copyright (c) 2020-2025, NVIDIA CORPORATION & AFFILIATES) |
| Bend Studio's screen-space shadows: the wavefront layout towards the light's screen point, the dispatch list around it, the shared-memory depth line with perspective correction, the hard / averaged / fading sample groups, the edge test and precision offset, the default tuning values (ported to Slang and Rust, modified: Vulkan's y-down clip space, edges ignored, a thicker default surface, the light's own pixel written lit) | `engine_render/shaders/contact.slang`, `engine_render/src/contact.rs` (`bend_dispatches`) | Sony Interactive Entertainment (Bend Studio), `bend_sss_gpu.h`, `bend_sss_cpu.h` (2023), from bendstudio.com/blog/inside-bend-screen-space-shadows | Apache-2.0 (Copyright 2023 Sony Interactive Entertainment, below) |
| FidelityFX DOF 1.1's passes, ported to Slang and Rust: the depth tiles and the largest reach of a tile, their dilation by scatter-as-gather, the bilateral downsample, the blur's per-wave tile classification, its rings outside-in with the sample stream's affine step, the far field's two buckets merged by the rings' overlap, the near field's 1 / r² weights, opacity and background fill, the composite's 3 × 3 medians of luminance, upscaling, fixed 3 × 3 blur and blending (modified: inverse depth instead of signed circles of confusion, the near field from a radius of one pixel, no ring merging, the ring count per workgroup, a separate output, 32-bit only) | `engine_render/shaders/dof.slang`, `engine_render/src/dof.rs` | AMD FidelityFX SDK v1.1.4, `sdk/include/FidelityFX/gpu/dof/ffx_dof_*.h`, `sdk/src/components/dof/ffx_dof.cpp` (studied from the SDK's repository; not vendored) | MIT (Copyright (C) 2024 Advanced Micro Devices, Inc., `third_party/FidelityFX-SDK/LICENSE.txt`) |
| hash22 ("Hash without Sine"), through FidelityFX DOF: the depth of field kernel's fixed offset per pixel | `engine_render/shaders/dof.slang` (`dofBlur`) | David Hoskins, shadertoy.com/view/4djSRW | MIT (Copyright (c) 2014 David Hoskins, below) |
| Simulation matrices for protanomaly and deuteranomaly at severities 0, 0.1, …, 1 (linear RGB) | `engine_render/src/color_vision.rs` (`PROTAN`, `DEUTAN`) | G. M. Machado, M. M. Oliveira, L. A. F. Fernandes, "A Physiologically-based Model for Simulation of Color Vision Deficiency", IEEE TVCG 15(6), 2009; the table on the authors' page, inf.ufrgs.br/~oliveira/pubs_files/CVD_Simulation/CVD_Simulation.html (checked 2026-10-15) | published research data, cited (the page states no license; it asks for the paper's citation) |
| Brettel, Viénot and Mollon's tritanopia (1997) in linear RGB: the two half-planes' projection matrices and the separation plane's normal | `engine_render/src/color_vision.rs` (`TRITAN_A`, `TRITAN_B`, `TRITAN_PLANE`) | libDaltonLens, `libDaltonLens.c` (Nicolas Burrus, github.com/DaltonLens/libDaltonLens, checked 2026-10-15) | Unlicense (public domain) |
| Daltonization's error shift for red-green deficiencies, `[[0, 0, 0], [0.7, 1, 0], [0.7, 0, 1]]` | `engine_render/src/color_vision.rs` (`SHIFT_RED_GREEN`) | O. Fidaner, P. Lin, N. Ozguven, "Analysis of Color Blindness", Stanford, 2005 | published method, cited |
| CoACD's convex decomposition, ported to Rust: the mesh normalized to a longest side of 2, the manifold remesh's parameters (100 cells across, the surface 0.55 of a cell out), the concavity (the larger of 0.3 × the radius of a sphere of the hull's extra volume and the boundary Hausdorff distance over 2,000 sampled points), the tree search (150 iterations, 3 cuts deep, 20 candidate planes per axis, a rollout through each axis's middle plane by the volume term, UCB with C = the cost over the depth over √2, a path's quality its worst part), the refinement of the first cut along its axis, the merge by pair costs updated after each merge. Modified: our own remesh by marching tetrahedra (no OpenVDB), caps by ear clipping (no CDT), samples by Roberts's R2 sequence (CoACD's Sobol code is LGPL and not used), the search on a mesh simplified by quadric edge collapses, the faces where merged parts touch left out of the Hausdorff term | `engine_collision/src/decompose/` | CoACD, `SarahWeiii/CoACD` (X. Wei, M. Liu, Z. Ling, H. Su, SIGGRAPH 2022), `src/process.cpp`, `mcts.cpp`, `cost.cpp`, `hausdorff.h`, `preprocess.cpp`, commit 131010c | MIT (Copyright (c) 2022 Xinyue Wei, Minghua Liu, below) |
| unicode-bidi's implementation of UAX #9, adapted: the paragraph level and FSIs (P2, P3), the explicit levels and level runs (X1 to X8, BD7), the isolating run sequences and their sos and eos (X10), weak types (W1 to W7), bracket pairs (BD16, N0), neutrals (N1, N2), implicit levels (I1, I2), L1 and L2. Modified: per character instead of per byte, a sequence's runs linked through two arrays, every buffer kept between calls, an unstable sort of the bracket pairs (no allocation), nothing done for text with nothing right to left; 91,707 of Unicode 16's conformance cases pass | `engine_text/src/bidi.rs` | unicode-bidi 0.3.18, `servo/unicode-bidi`, `src/lib.rs`, `explicit.rs`, `implicit.rs`, `prepare.rs` | MIT OR Apache-2.0, taken under MIT (below) |

### MIT license (unicode-bidi)

The adapted `engine_text/src/bidi.rs` says in its header what changed: levels per character,
isolating run sequences as linked runs, buffers kept between calls, a pass skipped for text
with nothing right to left.

```
Copyright (c) 2015 The Rust Project Developers
Copyright 2015, The Servo Project Developers (the authors of unicode-bidi)

Permission is hereby granted, free of charge, to any
person obtaining a copy of this software and associated
documentation files (the "Software"), to deal in the
Software without restriction, including without
limitation the rights to use, copy, modify, merge,
publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software
is furnished to do so, subject to the following
conditions:

The above copyright notice and this permission notice
shall be included in all copies or substantial portions
of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF
ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED
TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A
PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT
SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION
OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR
IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

### MIT license (Baking Lab)

```
Copyright (c) 2016 MJP

Permission is hereby granted, free of charge, to any person obtaining a copy of this
software and associated documentation files (the "Software"), to deal in the Software
without restriction, including without limitation the rights to use, copy, modify,
merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

### MIT license (NVIDIA Streamline)

```
Copyright (c) 2022-2023 NVIDIA CORPORATION. All rights reserved

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### MIT license (FidelityFX Parallel Sort)

```
Copyright (c) 2020 Advanced Micro Devices, Inc. All rights reserved.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
```

### MIT license (FidelityFX SSSR)

```
Copyright (c) 2021 Advanced Micro Devices, Inc. All rights reserved.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in
all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.  IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN
THE SOFTWARE.
```

### MIT license (Hash without Sine)

```
Copyright (c)2014 David Hoskins.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### MIT license (XeGTAO)

```
Copyright (C) 2016-2021, Intel Corporation

Permission is hereby granted, free of charge, to any person obtaining a copy of this
software and associated documentation files (the "Software"), to deal in the Software
without restriction, including without limitation the rights to use, copy, modify,
merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit
persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or
substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED,
INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR
PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE
FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER
DEALINGS IN THE SOFTWARE.
```

### MIT license (UnrealEngineSkyAtmosphere)

```
MIT License

Copyright (c) 2020 Epic Games, Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

### BSD 3-Clause license (precomputed_atmospheric_scattering)

```
Copyright (c) 2017 Eric Bruneton
All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
this list of conditions and the following disclaimer in the documentation
and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its contributors
may be used to endorse or promote products derived from this software without
specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### BSD 3-Clause license (FLIP)

```
Copyright (c) 2020-2025, NVIDIA CORPORATION & AFFILIATES. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are met:

1. Redistributions of source code must retain the above copyright notice, this
list of conditions and the following disclaimer.

2. Redistributions in binary form must reproduce the above copyright notice,
this list of conditions and the following disclaimer in the documentation
and/or other materials provided with the distribution.

3. Neither the name of the copyright holder nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS "AS IS"
AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO, THE
IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR A PARTICULAR PURPOSE ARE
DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT HOLDER OR CONTRIBUTORS BE LIABLE
FOR ANY DIRECT, INDIRECT, INCIDENTAL, SPECIAL, EXEMPLARY, OR CONSEQUENTIAL
DAMAGES (INCLUDING, BUT NOT LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR
SERVICES; LOSS OF USE, DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER
CAUSED AND ON ANY THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY,
OR TORT (INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

### ACES license (A.M.P.A.S.)

```
Academy Color Encoding System (ACES) software and tools are provided by the Academy under
the following terms and conditions: A worldwide, royalty-free, non-exclusive right to
copy, modify, create derivatives, and use, in source and binary forms, is hereby granted,
subject to acceptance of this license.

Copyright © 2015 Academy of Motion Picture Arts and Sciences (A.M.P.A.S.). Portions
contributed by others as indicated. All rights reserved.

Performance of any of the aforementioned acts indicates acceptance to be bound by the
following terms and conditions:

* Copies of source code, in whole or in part, must retain the above copyright notice,
  this list of conditions and the Disclaimer of Warranty.
* Use in binary form must retain the above copyright notice, this list of conditions and
  the Disclaimer of Warranty in the documentation and/or other materials provided with
  the distribution.
* Nothing in this license shall be deemed to grant any rights to trademarks, copyrights,
  patents, trade secrets or any other intellectual property of A.M.P.A.S. or any
  contributors, except as expressly stated herein.
* Neither the name "A.M.P.A.S." nor the name of any other contributors to this software
  may be used to endorse or promote products derivative of or based on this software
  without express prior written permission of A.M.P.A.S. or the contributors, as
  appropriate.

This license shall be construed pursuant to the laws of the State of California, and any
disputes related thereto shall be subject to the jurisdiction of the courts therein.

Disclaimer of Warranty.

* Use in binary form must retain the above copyright notice, this list of
conditions and the Disclaimer of Warranty in the documentation and/or other
materials provided with the distribution.

* Nothing in this license shall be deemed to grant any rights to trademarks,
copyrights, patents, trade secrets or any other intellectual property of
A.M.P.A.S. or any contributors, except as expressly stated herein.

* Neither the name "A.M.P.A.S." nor the name of any other contributors to this
software may be used to endorse or promote products derivative of or based on
this software without express prior written permission of A.M.P.A.S. or the
contributors, as appropriate.

This license shall be construed pursuant to the laws of the State of
California, and any disputes related thereto shall be subject to the
jurisdiction of the courts therein.

Disclaimer of Warranty: THIS SOFTWARE IS PROVIDED BY A.M.P.A.S. AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT LIMITED TO,
THE IMPLIED WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE, AND
NON-INFRINGEMENT ARE DISCLAIMED. IN NO EVENT SHALL A.M.P.A.S., OR ANY
CONTRIBUTORS OR DISTRIBUTORS, BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, RESITUTIONARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE, DATA, OR
PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY THEORY OF
LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT (INCLUDING NEGLIGENCE
OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE OF THIS SOFTWARE, EVEN IF
ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.

WITHOUT LIMITING THE GENERALITY OF THE FOREGOING, THE ACADEMY SPECIFICALLY
DISCLAIMS ANY REPRESENTATIONS OR WARRANTIES WHATSOEVER RELATED TO PATENT OR
OTHER INTELLECTUAL PROPERTY RIGHTS IN THE ACADEMY COLOR ENCODING SYSTEM, OR
APPLICATIONS THEREOF, HELD BY PARTIES OTHER THAN A.M.P.A.S.,WHETHER DISCLOSED OR
UNDISCLOSED.
```

### Apache License 2.0 (Bend Studio screen-space shadows)

```
Copyright 2023 Sony Interactive Entertainment.

Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at

    http://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
```

### MIT license (CoACD)

```
MIT License

Copyright (c) 2022 Xinyue Wei, Minghua Liu

Permission is hereby granted, free of charge, to any person obtaining a copy
of this software and associated documentation files (the "Software"), to deal
in the Software without restriction, including without limitation the rights
to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
copies of the Software, and to permit persons to whom the Software is
furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all
copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
SOFTWARE.
```

The adapted files state the changes made (`contact.slang`'s header, `contact.rs`).
