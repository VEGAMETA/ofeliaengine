//! An isolated process measures live Rust bytes after complete rav1d decode cycles.
#![cfg(debug_assertions)]
#![allow(clippy::unwrap_used, clippy::print_stdout)]

use engine_core::alloc::{EngineAllocator, heap_stats};
use engine_video::player::PreparedVideo;
use engine_video::software::{Settings, SoftwareDecoder};

#[global_allocator]
static HEAP: EngineAllocator = EngineAllocator::new();

#[test]
fn software_video_releases_picture_metadata_after_decode_and_drain() {
    let clip = PreparedVideo::prepare(
        std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../engine_video/tests/clips/svt_8bit_320x180.webm"
        ))
        .unwrap()
        .into(),
    )
    .unwrap();
    let decode = || {
        let mut decoder = SoftwareDecoder::new(&Settings {
            threads: 1,
            ..Settings::default()
        })
        .unwrap();
        let mut frames = 0;
        for unit in clip.units().iter() {
            decoder
                .decode(unit.bytes(clip.data()), unit.time_ns, |_| frames += 1)
                .unwrap();
        }
        decoder.finish(|_| frames += 1).unwrap();
        assert_eq!(frames, 60);
    };
    decode();
    let before = heap_stats().unwrap().allocated;
    for _ in 0..8 {
        decode();
    }
    let after = heap_stats().unwrap().allocated;
    println!("live Rust bytes after 480 pictures: {before} -> {after}");
    assert!(
        after <= before,
        "software decoder retained {} bytes",
        after - before
    );
}
