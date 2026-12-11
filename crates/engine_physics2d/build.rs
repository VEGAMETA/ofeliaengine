//! Builds the vendored Box2D v3.2.0 (third_party/box2d, MIT) and `csrc/shim.c` as one
//! static library, always optimized: Box2D is small (about 40 C files), so no cache is
//! needed, but debug-built physics would be too slow to use in `dev` builds.

// A build script has no caller to return errors to: a missing vendored tree must stop the
// build with its path.
#![allow(clippy::expect_used)]

use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../third_party/box2d");
    let mut build = cc::Build::new();
    build
        .std("c17")
        .opt_level(3)
        .debug(false)
        .warnings(false)
        .include(root.join("include"))
        .include(root.join("src"));
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() != Ok("msvc") {
        // Strict C17 hides `clock_gettime` (Box2D's timer) on the non-Windows hosts that
        // build the engine for checks.
        build.define("_POSIX_C_SOURCE", "199309L");
    }
    let mut sources: Vec<PathBuf> = std::fs::read_dir(root.join("src"))
        .expect("third_party/box2d/src")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "c"))
        .collect();
    sources.sort();
    let compiler = build.get_compiler();
    let x86 = matches!(
        std::env::var("CARGO_CFG_TARGET_ARCH").as_deref(),
        Ok("x86" | "x86_64")
    );
    if x86 && compiler.is_like_msvc() && !compiler.is_like_clang_cl() {
        // As in the upstream CMake build, isolate the AVX2 instructions in the
        // runtime-dispatched wide solver. The rest of the library keeps SSE2.
        let wide = sources
            .iter()
            .position(|path| {
                path.file_name()
                    .is_some_and(|name| name == "contact_solver_w8.c")
            })
            .expect("Box2D wide solver source");
        let wide = sources.remove(wide);
        let objects = build
            .clone()
            .file(&wide)
            .flag("/arch:AVX2")
            .compile_intermediates();
        build.objects(objects);
    }
    build.file("csrc/shim.c").files(sources);
    build.compile("box2d");
    println!("cargo:rerun-if-changed=csrc/shim.c");
    println!("cargo:rerun-if-changed={}", root.display());
}
