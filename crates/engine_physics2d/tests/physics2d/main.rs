//! engine_physics2d's tests in one binary (ADR 0077): one link for all of them instead of one
//! per file. Each module was a test file of its own.

mod box2d;
mod joints;
mod queries2d;
