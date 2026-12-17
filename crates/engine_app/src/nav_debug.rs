//! Opt-in bounded ring buffer for recording recent navigation queries during Play
//! (`View → Navigation` debug visualization, E14.2).
//!
//! When disabled (the default), no buffer is allocated and navigation queries perform zero
//! copies. When enabled, a fixed-size ring buffer is allocated once and subsequent
//! recordings overwrite old slots in place with zero heap allocations.

use engine_core::math::Vec3;
use engine_nav::{PathStatus, Raycast};

/// Maximum number of recent navigation queries retained in the debug ring buffer.
pub const MAX_NAV_DEBUG_ENTRIES: usize = 32;

/// Maximum number of path corners stored inline per recorded query.
pub const MAX_NAV_DEBUG_CORNERS: usize = 64;

/// Kind and outcome of a recorded navigation query.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NavDebugKind {
    /// A `nav.path` query.
    Path {
        /// Resulting path status (`Complete`, `Partial`, or `None`).
        status: PathStatus,
    },
    /// A `nav.raycast` query.
    Raycast {
        /// Resulting 2D mesh raycast outcome (`Reached`, `Blocked`, or `OffMesh`).
        result: Raycast,
    },
}

/// One recorded navigation query, stored inline with no heap allocations.
#[derive(Debug, Clone, Copy)]
pub struct NavDebugEntry {
    /// Query kind and result.
    pub kind: NavDebugKind,
    /// Requested start position.
    pub from: Vec3,
    /// Requested target position.
    pub to: Vec3,
    /// Inline path corners (valid up to `corner_count`).
    pub corners: [Vec3; MAX_NAV_DEBUG_CORNERS],
    /// Number of valid entries in `corners`.
    pub corner_count: usize,
    /// Whether the path had more than [`MAX_NAV_DEBUG_CORNERS`] corners and was clipped for display.
    pub truncated: bool,
}

impl NavDebugEntry {
    const EMPTY: Self = Self {
        kind: NavDebugKind::Path {
            status: PathStatus::None,
        },
        from: Vec3::ZERO,
        to: Vec3::ZERO,
        corners: [Vec3::ZERO; MAX_NAV_DEBUG_CORNERS],
        corner_count: 0,
        truncated: false,
    };

    /// The stored path corners slice.
    #[must_use]
    pub fn corners(&self) -> &[Vec3] {
        &self.corners[..self.corner_count]
    }
}

/// Bounded pre-allocated ring buffer of recent navigation queries.
#[derive(Debug, Default)]
pub struct NavDebugLog {
    enabled: bool,
    entries: Vec<NavDebugEntry>,
    head: usize,
    len: usize,
    dropped: u64,
}

impl NavDebugLog {
    /// Enables or disables query recording. Enabling allocates the fixed ring once;
    /// disabling stops recording and clears entries.
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            if self.entries.len() < MAX_NAV_DEBUG_ENTRIES {
                self.entries
                    .resize(MAX_NAV_DEBUG_ENTRIES, NavDebugEntry::EMPTY);
            }
        } else {
            self.clear();
        }
    }

    /// Whether query recording is currently active.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Clears recorded entries while keeping the ring's capacity.
    pub fn clear(&mut self) {
        self.head = 0;
        self.len = 0;
        self.dropped = 0;
    }

    /// Number of currently stored entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether no entries are currently stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Number of older entries overwritten since the last [`Self::clear`].
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Records a path query when enabled; does nothing when disabled.
    pub fn record_path(&mut self, from: Vec3, to: Vec3, status: PathStatus, corners: &[Vec3]) {
        if !self.enabled || self.entries.is_empty() {
            return;
        }
        let slot = self.next_slot();
        slot.kind = NavDebugKind::Path { status };
        slot.from = from;
        slot.to = to;
        let count = corners.len().min(MAX_NAV_DEBUG_CORNERS);
        slot.corners[..count].copy_from_slice(&corners[..count]);
        slot.corner_count = count;
        slot.truncated = corners.len() > MAX_NAV_DEBUG_CORNERS;
    }

    /// Records a raycast query when enabled; does nothing when disabled.
    pub fn record_raycast(&mut self, from: Vec3, to: Vec3, result: Raycast) {
        if !self.enabled || self.entries.is_empty() {
            return;
        }
        let slot = self.next_slot();
        slot.kind = NavDebugKind::Raycast { result };
        slot.from = from;
        slot.to = to;
        slot.corner_count = 0;
        slot.truncated = false;
    }

    /// Iterates stored entries from oldest to newest.
    pub fn iter(&self) -> impl Iterator<Item = &NavDebugEntry> {
        let cap = self.entries.len();
        let start = if cap == 0 || self.len < cap {
            0
        } else {
            self.head
        };
        (0..self.len).map(move |i| &self.entries[(start + i) % cap])
    }

    fn next_slot(&mut self) -> &mut NavDebugEntry {
        let cap = self.entries.len();
        let index = self.head;
        self.head = (self.head + 1) % cap;
        if self.len < cap {
            self.len += 1;
        } else {
            self.dropped += 1;
        }
        &mut self.entries[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_log_records_nothing_and_ring_wraps_bounded() {
        let mut log = NavDebugLog::default();
        assert!(!log.is_enabled());
        log.record_path(
            Vec3::ZERO,
            Vec3::X,
            PathStatus::Complete,
            &[Vec3::ZERO, Vec3::X],
        );
        assert!(log.is_empty());

        log.set_enabled(true);
        for i in 0..(MAX_NAV_DEBUG_ENTRIES + 5) {
            let p = Vec3::new(i as f32, 0.0, 0.0);
            log.record_raycast(p, p + Vec3::X, Raycast::Reached);
        }
        assert_eq!(log.len(), MAX_NAV_DEBUG_ENTRIES);
        assert_eq!(log.dropped(), 5);
        let first = log.iter().next().unwrap();
        assert_eq!(first.from.x, 5.0);

        // Clipping corners beyond MAX_NAV_DEBUG_CORNERS sets truncated without panicking.
        let many = vec![Vec3::ONE; MAX_NAV_DEBUG_CORNERS + 10];
        log.record_path(Vec3::ZERO, Vec3::ONE, PathStatus::Complete, &many);
        let last = log.iter().last().unwrap();
        assert_eq!(last.corner_count, MAX_NAV_DEBUG_CORNERS);
        assert!(last.truncated);

        log.set_enabled(false);
        assert!(log.is_empty());
    }
}
