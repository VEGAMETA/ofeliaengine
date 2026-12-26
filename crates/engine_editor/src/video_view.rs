//! Single active `.webm` inspector preview player (ADR 0100, E14.6c):
//!
//! - Only one preview player lives at a time, opened when a `.webm` asset is inspected in
//!   Edit mode and closed when another file/entity is selected or Play starts.
//! - Starts paused with sound OFF until the user explicitly presses Play.
//! - Displays the live GPU video texture directly via bindless `UiImage` (no CPU readback).
//! - Scrubbing coalesces seek requests: only the latest requested timestamp is sent to the
//!   decoder, discarding stale intermediate positions.
//! - Reports resolution, duration, bit depth, Opus track, and actual GPU/CPU decoder plus
//!   software fallback reason when known, with zero steady-state heap allocations.

use std::fmt::Write as _;
use std::path::PathBuf;

use engine_app::{VideoDecoderKind, VideoDesc, VideoId, VideoLoadStatus, Videos};
use engine_scene::AssetId;

use crate::sound_view::clock;

/// The `.webm` video asset currently previewed in the inspector.
pub(crate) struct VideoView {
    /// Its asset id.
    pub(crate) id: AssetId,
    /// Its full file path on disk.
    path: PathBuf,
    /// Active [`VideoId`] in [`Videos`], opened lazily on the first sync.
    pub(crate) video_id: Option<VideoId>,
    /// Playback toggle requested by the user (starts `false` -> sound OFF in Edit mode).
    pub(crate) playing: bool,
    /// Loop toggle requested by the user.
    pub(crate) looping: bool,
    /// Whether the user has explicitly started playback (unmutes audio).
    sound_unmuted: bool,
    /// Applied `playing` / `looping` / `sound_unmuted` flags mirrored into `Videos`.
    applied_playing: bool,
    applied_looping: bool,
    applied_sound: bool,
    /// Normalized scrub bar drag position `[0, 1]`, while dragging.
    pub(crate) scrub: Option<f32>,
    /// Latest coalesced seek target in seconds (overwrites stale intermediate seeks).
    pending_seek: Option<f64>,
    /// Display size in pixels once known.
    pub(crate) size: Option<[u32; 2]>,
    /// Clip duration in seconds once known.
    pub(crate) duration: Option<f64>,
    /// Current playback time in seconds.
    pub(crate) position: f64,
    /// Bindless GPU texture index once at least one frame has been converted.
    pub(crate) texture_index: Option<u32>,
    /// Failure reason if the clip could not be opened or decoded.
    pub(crate) failed: Option<String>,
    /// Whether static metadata strings (`size_text`, `length_text`, `format_text`) are filled.
    facts_written: bool,
    last_decoder_kind: Option<VideoDecoderKind>,
    last_fallback: String,
    /// Pre-allocated UI display strings (zero steady-state allocations).
    pub(crate) time: String,
    pub(crate) size_text: String,
    pub(crate) length_text: String,
    pub(crate) format_text: String,
    pub(crate) decoder_text: String,
}

impl VideoView {
    /// Creates a new inactive preview state for video asset `id` at `path`.
    pub(crate) fn open(id: AssetId, path: PathBuf) -> Self {
        Self {
            id,
            path,
            video_id: None,
            playing: false,
            looping: false,
            sound_unmuted: false,
            applied_playing: false,
            applied_looping: false,
            applied_sound: false,
            scrub: None,
            pending_seek: None,
            size: None,
            duration: None,
            position: 0.0,
            texture_index: None,
            failed: None,
            facts_written: false,
            last_decoder_kind: None,
            last_fallback: String::with_capacity(64),
            time: String::with_capacity(32),
            size_text: String::with_capacity(24),
            length_text: String::with_capacity(16),
            format_text: String::with_capacity(32),
            decoder_text: String::with_capacity(64),
        }
    }

    /// Toggles Play / Pause. Pressing Play explicitly enables audio output.
    pub(crate) fn toggle_play(&mut self) {
        self.playing = !self.playing;
        if self.playing {
            self.sound_unmuted = true;
        }
    }

    /// Toggles looping.
    pub(crate) fn toggle_loop(&mut self) {
        self.looping = !self.looping;
    }

    /// Requests a seek to `seconds`, overwriting any previously queued unsubmitted seek so
    /// scrubbing processes only the latest requested position (ADR 0100, E14.6c).
    pub(crate) fn request_seek(&mut self, seconds: f64) {
        let clamped = if seconds.is_finite() {
            let max = self.duration.unwrap_or(f64::INFINITY);
            seconds.clamp(0.0, max)
        } else {
            0.0
        };
        self.pending_seek = Some(clamped);
        self.position = clamped;
    }

    /// Takes the latest coalesced seek target, if any.
    pub(crate) fn take_pending_seek(&mut self) -> Option<f64> {
        self.pending_seek.take()
    }

    /// Synchronizes this preview with the player's [`Videos`] manager (0 steady-state allocs).
    pub(crate) fn sync(&mut self, videos: &mut Videos) {
        let vid = match self.video_id {
            Some(vid) => vid,
            None => {
                let rev = videos.asset_revision(self.id);
                let vid = videos.open_asset(
                    self.id,
                    self.path.clone(),
                    rev,
                    VideoDesc {
                        autoplay: self.playing,
                        looping: self.looping,
                        sound: self.sound_unmuted,
                        ..VideoDesc::default()
                    },
                );
                self.video_id = Some(vid);
                self.applied_playing = self.playing;
                self.applied_looping = self.looping;
                self.applied_sound = self.sound_unmuted;
                vid
            }
        };

        // Flush only the latest coalesced scrub seek (discarding stale intermediate drags).
        let submitted_seek = self.take_pending_seek();
        if let Some(seek_to) = submitted_seek {
            videos.seek(vid, seek_to);
        }
        if self.looping != self.applied_looping {
            videos.set_looping(vid, self.looping);
            self.applied_looping = self.looping;
        }
        if self.sound_unmuted != self.applied_sound {
            videos.set_sound_enabled(vid, self.sound_unmuted);
            self.applied_sound = self.sound_unmuted;
        }
        if self.playing != self.applied_playing {
            if self.playing {
                videos.play(vid);
            } else {
                videos.pause(vid);
            }
            self.applied_playing = self.playing;
        }

        // Pull status, texture index, clock, and metadata back from `Videos`.
        match videos.status(vid) {
            Some(VideoLoadStatus::Failed) => {
                let why = videos.error(vid).unwrap_or("video decode failed");
                if self.failed.as_deref() != Some(why) {
                    self.failed = Some(why.to_owned());
                }
                self.playing = false;
                self.applied_playing = false;
                self.texture_index = None;
            }
            Some(VideoLoadStatus::Open) => {
                self.failed = None;
                self.texture_index = videos.texture_index(vid);
                if videos.has_ended(vid) && !self.looping {
                    self.playing = false;
                    self.applied_playing = false;
                }
                if self.scrub.is_none()
                    && submitted_seek.is_none()
                    && let Some(t) = videos.time(vid)
                {
                    self.position = t;
                }
            }
            Some(VideoLoadStatus::Loading) | None => {}
        }

        if let Some(size) = videos.size(vid) {
            self.size = Some(size);
        }
        if let Some(dur) = videos.duration(vid) {
            self.duration = Some(dur);
        }

        if !self.facts_written
            && let Some(prep) = videos.prepared(vid)
        {
            let [w, h] = prep.size();
            self.size = Some([w, h]);
            self.duration = Some(prep.duration());
            self.size_text.clear();
            let _ = write!(self.size_text, "{w} \u{00d7} {h}");
            self.length_text.clear();
            clock(&mut self.length_text, prep.duration());
            self.format_text.clear();
            let _ = write!(
                self.format_text,
                "AV1 {}-bit \u{00b7} {}",
                prep.bit_depth(),
                if prep.has_audio() { "Opus" } else { "no audio" }
            );
            self.facts_written = true;
        }

        let dk = videos.decoder_kind(vid);
        let fb = videos.fallback_reason(vid).unwrap_or("");
        if dk != self.last_decoder_kind || fb != self.last_fallback.as_str() {
            self.last_decoder_kind = dk;
            self.last_fallback.clear();
            self.last_fallback.push_str(fb);
            self.decoder_text.clear();
            format_decoder(&mut self.decoder_text, dk, (!fb.is_empty()).then_some(fb));
        }

        let display_pos = match (self.scrub, self.duration) {
            (Some(along), Some(dur)) => f64::from(along) * dur,
            _ => self.position,
        };
        self.write_time(display_pos);
    }

    /// Aspect ratio (`width / height`) clamped to a reasonable inspector preview range.
    pub(crate) fn aspect(&self) -> f32 {
        match self.size {
            Some([w, h]) if w > 0 && h > 0 => (w as f32 / h as f32).clamp(0.4, 2.5),
            _ => 16.0 / 9.0,
        }
    }

    /// Playhead fraction `[0, 1]`, preferring active scrub position while dragging.
    pub(crate) fn playhead(&self) -> Option<f32> {
        if let Some(along) = self.scrub {
            return Some(along.clamp(0.0, 1.0));
        }
        let dur = self.duration?;
        if dur <= 1e-6 {
            return Some(0.0);
        }
        Some((self.position / dur).clamp(0.0, 1.0) as f32)
    }

    /// Whether static metadata has been populated.
    pub(crate) fn has_facts(&self) -> bool {
        self.facts_written
    }

    /// Note shown over the video box while loading or on failure.
    pub(crate) fn note(&self) -> &str {
        if let Some(err) = self.failed.as_deref() {
            err
        } else if self.texture_index.is_none() {
            "Loading\u{2026}"
        } else {
            ""
        }
    }

    fn write_time(&mut self, at: f64) {
        self.time.clear();
        clock(&mut self.time, at);
        if let Some(dur) = self.duration {
            self.time.push_str(" / ");
            clock(&mut self.time, dur);
        }
    }
}

/// Formats active GPU/CPU decoder backend and fallback reason into `out` (0 allocations).
pub(crate) fn format_decoder(
    out: &mut String,
    kind: Option<VideoDecoderKind>,
    fallback_reason: Option<&str>,
) {
    match kind {
        Some(VideoDecoderKind::Gpu) => out.push_str("GPU (Vulkan Video)"),
        Some(VideoDecoderKind::Software) => {
            out.push_str("CPU (rav1d)");
            if let Some(reason) = fallback_reason
                && !reason.is_empty()
            {
                out.push_str(" \u{2014} ");
                out.push_str(reason);
            }
        }
        None => out.push_str("Idle"),
    }
}

/// Formats a linear audio gain (`VideoSource::volume`) as decibels into `out` (0 allocations).
pub(crate) fn format_db(out: &mut String, linear: f32) {
    if !linear.is_finite() || linear <= 1e-6 {
        out.push_str("\u{2212}\u{221e} dB");
        return;
    }
    let db = 20.0 * linear.log10();
    if db < -0.05 {
        let _ = write!(out, "\u{2212}{:.1} dB", -db);
    } else if db > 0.05 {
        let _ = write!(out, "+{db:.1} dB");
    } else {
        out.push_str("0.0 dB");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_coalesces_to_latest_seek_discarding_stale_requests() {
        let mut view = VideoView::open(AssetId::new(), PathBuf::from("videos/clip.webm"));
        view.duration = Some(10.0);
        // Rapid drag submits many intermediate timestamps; only the last one survives.
        view.request_seek(1.2);
        view.request_seek(2.4);
        view.request_seek(7.85);
        assert_eq!(view.take_pending_seek(), Some(7.85));
        assert_eq!(view.take_pending_seek(), None);
        // Clamping out-of-range and NaN timestamps.
        view.request_seek(99.0);
        assert_eq!(view.take_pending_seek(), Some(10.0));
        view.request_seek(f64::NAN);
        assert_eq!(view.take_pending_seek(), Some(0.0));
    }

    #[test]
    fn preview_starts_silent_until_explicit_play_press() {
        let mut view = VideoView::open(AssetId::new(), PathBuf::from("videos/clip.webm"));
        assert!(!view.playing);
        assert!(!view.sound_unmuted);
        view.toggle_play();
        assert!(view.playing);
        assert!(view.sound_unmuted);
        view.toggle_play();
        assert!(!view.playing);
    }

    #[test]
    fn format_db_and_decoder_text_match_spec() {
        let mut s = String::new();
        format_db(&mut s, 1.0);
        assert_eq!(s, "0.0 dB");
        s.clear();
        format_db(&mut s, 0.5);
        assert_eq!(s, "\u{2212}6.0 dB");
        s.clear();
        format_db(&mut s, 0.0);
        assert_eq!(s, "\u{2212}\u{221e} dB");
        s.clear();
        format_db(&mut s, 2.0);
        assert_eq!(s, "+6.0 dB");

        s.clear();
        format_decoder(&mut s, Some(VideoDecoderKind::Gpu), None);
        assert_eq!(s, "GPU (Vulkan Video)");
        s.clear();
        format_decoder(
            &mut s,
            Some(VideoDecoderKind::Software),
            Some("ENGINE_VIDEO_DECODE=0"),
        );
        assert_eq!(s, "CPU (rav1d) \u{2014} ENGINE_VIDEO_DECODE=0");
    }
}
