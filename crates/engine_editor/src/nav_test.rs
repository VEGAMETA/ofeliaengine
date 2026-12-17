//! Interactive viewport Test Path tool and Play-mode navigation query debug overlay (E14.2).
//!
//! Uses [`engine_nav::DEFAULT_EXTENT`] — identical to [`engine_app::Player`] and Luau — and
//! reuses all vertex, line, and string buffers so steady-state frames allocate zero bytes.

use engine_app::{NavDebugKind, NavDebugLog};
use engine_core::math::{Vec2, Vec3};
use engine_nav::{DEFAULT_EXTENT, NavMesh, PathStatus, Raycast};
use std::fmt::Write as _;

/// Handle pick radius in logical pixels.
const HANDLE_RADIUS_PX: f32 = 14.0;
/// Vertical lift of test-path lines above the navmesh overlay (+0.02 m) to avoid z-fighting.
const PATH_LIFT: f32 = 0.06;
/// Height of vertical pin markers at A, B, and partial-end points.
const PIN_HEIGHT: f32 = 0.75;
/// Half-width of ground crosses at markers.
const CROSS_RADIUS: f32 = 0.22;

/// Interactive Test Path state and pre-allocated render buffers.
pub(crate) struct NavTestPath {
    /// Whether interactive click-to-place Test Path mode is active.
    pub(crate) active: bool,
    /// Raw picked start point A (world space).
    pub(crate) start: Option<Vec3>,
    /// Raw picked goal point B (world space).
    pub(crate) goal: Option<Vec3>,
    /// Start point snapped onto the navmesh via [`DEFAULT_EXTENT`].
    pub(crate) snapped_start: Option<Vec3>,
    /// Goal point snapped onto the navmesh via [`DEFAULT_EXTENT`].
    pub(crate) snapped_goal: Option<Vec3>,
    /// Currently dragged handle: `Some(0)` = A, `Some(1)` = B.
    pub(crate) dragging: Option<u8>,
    /// Currently hovered handle: `Some(0)` = A, `Some(1)` = B.
    pub(crate) hovered: Option<u8>,
    /// Last evaluated path status.
    pub(crate) status: PathStatus,
    /// Last evaluated path corners (reused across recomputations).
    pub(crate) corners: Vec<Vec3>,
    /// Real reachable endpoint (`corners.last()`), highlighted separately on `Partial` paths.
    pub(crate) reached_end: Option<Vec3>,
    /// Path polyline length in metres.
    pub(crate) path_length: f32,
    /// Direct 3D distance between raw start and goal in metres.
    pub(crate) straight_distance: f32,
    /// Detour 2D XZ straight-walkability raycast result.
    pub(crate) raycast: Option<Raycast>,
    /// Whether start and goal heights differ enough to sit on different floors.
    /// Detour's `raycast` evaluates 2D XZ walkability and ignores the target's Y height.
    pub(crate) different_floor: bool,
    /// World lines for the active path polyline.
    pub(crate) path_lines: Vec<[Vec3; 2]>,
    /// World lines for projection offsets and partial-path unreachable gaps.
    pub(crate) gap_lines: Vec<[Vec3; 2]>,
    /// World lines for A/B/reached-end pins and crosses.
    pub(crate) marker_lines: Vec<[Vec3; 2]>,
    /// Pre-allocated HUD summary string (empty when no points placed).
    pub(crate) hud: String,
    /// Play-mode debug line batches (populated only while `View: Navigation` is active in Play).
    pub(crate) play_complete_lines: Vec<[Vec3; 2]>,
    pub(crate) play_partial_lines: Vec<[Vec3; 2]>,
    pub(crate) play_ray_lines: Vec<[Vec3; 2]>,
}

impl Default for NavTestPath {
    fn default() -> Self {
        Self {
            active: false,
            start: None,
            goal: None,
            snapped_start: None,
            snapped_goal: None,
            dragging: None,
            hovered: None,
            status: PathStatus::None,
            corners: Vec::with_capacity(64),
            reached_end: None,
            path_length: 0.0,
            straight_distance: 0.0,
            raycast: None,
            different_floor: false,
            path_lines: Vec::with_capacity(64),
            gap_lines: Vec::with_capacity(32),
            marker_lines: Vec::with_capacity(32),
            hud: String::with_capacity(192),
            play_complete_lines: Vec::with_capacity(128),
            play_partial_lines: Vec::with_capacity(64),
            play_ray_lines: Vec::with_capacity(64),
        }
    }
}

impl NavTestPath {
    /// Whether at least one test-path point is placed.
    #[must_use]
    pub(crate) fn has_points(&self) -> bool {
        self.start.is_some() || self.goal.is_some()
    }

    /// Clears placed points and computed geometry without dropping buffer capacities.
    pub(crate) fn clear_points(&mut self) {
        self.start = None;
        self.goal = None;
        self.snapped_start = None;
        self.snapped_goal = None;
        self.dragging = None;
        self.hovered = None;
        self.status = PathStatus::None;
        self.corners.clear();
        self.reached_end = None;
        self.path_length = 0.0;
        self.straight_distance = 0.0;
        self.raycast = None;
        self.different_floor = false;
        self.path_lines.clear();
        self.gap_lines.clear();
        self.marker_lines.clear();
        self.hud.clear();
    }

    /// Clears Play-mode query lines without freeing storage.
    pub(crate) fn clear_play_lines(&mut self) {
        self.play_complete_lines.clear();
        self.play_partial_lines.clear();
        self.play_ray_lines.clear();
    }

    /// Hit-tests A (`0`) and B (`1`) handles against screen position `cursor` using `project`.
    pub(crate) fn hit_handle(
        &self,
        cursor: Vec2,
        scale: f32,
        project: impl Fn(Vec3) -> Option<Vec2>,
    ) -> Option<u8> {
        let max_d2 = (HANDLE_RADIUS_PX * scale.max(0.5)).powi(2);
        let mut best: Option<(u8, f32)> = None;
        for (idx, point) in [
            (0u8, self.snapped_start.or(self.start)),
            (1u8, self.snapped_goal.or(self.goal)),
        ] {
            let Some(world) = point else { continue };
            let Some(screen) = project(world) else {
                continue;
            };
            let d2 = screen.distance_squared(cursor);
            if d2 <= max_d2 && best.is_none_or(|(_, bd)| d2 < bd) {
                best = Some((idx, d2));
            }
        }
        best.map(|(idx, _)| idx)
    }

    /// Recomputes projections, path, straight-walkability raycast, lines, and HUD text.
    /// Allocates zero bytes once internal vectors and HUD string have capacity.
    pub(crate) fn recompute(&mut self, mesh: Option<&mut NavMesh>, agent_height: f32) {
        self.corners.clear();
        self.path_lines.clear();
        self.gap_lines.clear();
        self.marker_lines.clear();
        self.hud.clear();
        self.snapped_start = None;
        self.snapped_goal = None;
        self.reached_end = None;
        self.status = PathStatus::None;
        self.path_length = 0.0;
        self.straight_distance = 0.0;
        self.raycast = None;
        self.different_floor = false;

        if let Some(a) = self.start {
            if let Some(m) = mesh.as_deref() {
                self.snapped_start = m.nearest(a, DEFAULT_EXTENT);
            }
            push_marker(
                &mut self.marker_lines,
                self.snapped_start.unwrap_or(a),
                true,
            );
            if let Some(sa) = self.snapped_start
                && sa.distance_squared(a) > 0.02 * 0.02
            {
                self.gap_lines.push([a, sa]);
            }
        }
        if let Some(b) = self.goal {
            if let Some(m) = mesh.as_deref() {
                self.snapped_goal = m.nearest(b, DEFAULT_EXTENT);
            }
            push_marker(
                &mut self.marker_lines,
                self.snapped_goal.unwrap_or(b),
                false,
            );
            if let Some(sb) = self.snapped_goal
                && sb.distance_squared(b) > 0.02 * 0.02
            {
                self.gap_lines.push([b, sb]);
            }
        }

        let (Some(a), Some(b)) = (self.start, self.goal) else {
            if self.active {
                if self.start.is_none() {
                    self.hud
                        .push_str("Test Path: click a surface for start (A)  ·  Esc exits");
                } else {
                    self.hud
                        .push_str("Test Path: click a surface for target (B)  ·  Esc clears");
                }
            }
            return;
        };

        self.straight_distance = a.distance(b);
        let sa = self.snapped_start.unwrap_or(a);
        let sb = self.snapped_goal.unwrap_or(b);
        self.different_floor = (sb.y - sa.y).abs() > agent_height.max(0.5);

        let Some(mesh) = mesh else {
            let _ = write!(
                self.hud,
                "Test Path: None (no navmesh baked)  ·  straight {:.2} m",
                self.straight_distance
            );
            return;
        };

        self.status = mesh.path(a, b, DEFAULT_EXTENT, &mut self.corners);
        self.reached_end = self.corners.last().copied();
        self.path_length = self.corners.windows(2).map(|w| w[0].distance(w[1])).sum();
        self.raycast = Some(mesh.raycast(a, b, DEFAULT_EXTENT));

        let lift = Vec3::Y * PATH_LIFT;
        for pair in self.corners.windows(2) {
            self.path_lines.push([pair[0] + lift, pair[1] + lift]);
        }

        // On Partial paths, explicitly mark the real reachable endpoint and draw a dashed gap
        // from that endpoint to the requested target so the user sees where reachability stops.
        if self.status == PathStatus::Partial
            && let Some(end) = self.reached_end
        {
            push_diamond(&mut self.marker_lines, end + lift);
            push_dashed(&mut self.gap_lines, end + lift, sb + lift, 0.35);
        }

        let status_label = match self.status {
            PathStatus::Complete => "Complete",
            PathStatus::Partial => "Partial",
            PathStatus::None => "None",
        };
        let _ = write!(self.hud, "Test Path: {status_label}");
        if self.status != PathStatus::None {
            let _ = write!(
                self.hud,
                "  ·  path {:.2} m ({} corners)  ·  straight {:.2} m",
                self.path_length,
                self.corners.len(),
                self.straight_distance
            );
        } else {
            let _ = write!(self.hud, "  ·  straight {:.2} m", self.straight_distance);
        }
        if let Some(ray) = self.raycast {
            match ray {
                Raycast::Reached => {
                    if self.different_floor || self.status != PathStatus::Complete {
                        self.hud
                            .push_str("  ·  2D XZ clear (target height ignored)");
                    } else {
                        self.hud.push_str("  ·  2D mesh straight: clear");
                    }
                }
                Raycast::Blocked(t) => {
                    let _ = write!(
                        self.hud,
                        "  ·  2D mesh straight: blocked at {:.0}%",
                        t * 100.0
                    );
                }
                Raycast::OffMesh => {
                    self.hud.push_str("  ·  2D mesh straight: off mesh");
                }
            }
        }
    }

    /// Rebuilds Play-mode query visualization lines from the bounded [`NavDebugLog`].
    /// Allocates zero bytes once line vectors have capacity.
    pub(crate) fn rebuild_play_lines(&mut self, log: &NavDebugLog) {
        self.clear_play_lines();
        if !log.is_enabled() {
            return;
        }
        let lift = Vec3::Y * PATH_LIFT;
        for entry in log.iter() {
            match entry.kind {
                NavDebugKind::Path { status } => {
                    let target = match status {
                        PathStatus::Complete => &mut self.play_complete_lines,
                        PathStatus::Partial | PathStatus::None => &mut self.play_partial_lines,
                    };
                    for pair in entry.corners().windows(2) {
                        target.push([pair[0] + lift, pair[1] + lift]);
                    }
                    if status == PathStatus::Partial
                        && let Some(&end) = entry.corners().last()
                    {
                        push_diamond(target, end + lift);
                    }
                }
                NavDebugKind::Raycast { result } => match result {
                    Raycast::Reached => {
                        self.play_ray_lines
                            .push([entry.from + lift, entry.to + lift]);
                    }
                    Raycast::Blocked(t) => {
                        let hit = entry.from.lerp(entry.to, t.clamp(0.0, 1.0));
                        self.play_ray_lines.push([entry.from + lift, hit + lift]);
                        push_diamond(&mut self.play_ray_lines, hit + lift);
                    }
                    Raycast::OffMesh => {}
                },
            }
        }
    }
}

fn push_marker(out: &mut Vec<[Vec3; 2]>, at: Vec3, is_start: bool) {
    let base = at + Vec3::Y * PATH_LIFT;
    let top = base + Vec3::Y * PIN_HEIGHT;
    out.push([base, top]);
    let r = CROSS_RADIUS;
    if is_start {
        // Horizontal + cross for A.
        out.push([base - Vec3::X * r, base + Vec3::X * r]);
        out.push([base - Vec3::Z * r, base + Vec3::Z * r]);
    } else {
        // Diagonal X cross for B.
        let d1 = Vec3::new(r, 0.0, r) * 0.707;
        let d2 = Vec3::new(r, 0.0, -r) * 0.707;
        out.push([base - d1, base + d1]);
        out.push([base - d2, base + d2]);
    }
}

fn push_diamond(out: &mut Vec<[Vec3; 2]>, at: Vec3) {
    let r = CROSS_RADIUS * 1.1;
    let pts = [
        at + Vec3::X * r,
        at + Vec3::Z * r,
        at - Vec3::X * r,
        at - Vec3::Z * r,
    ];
    for i in 0..4 {
        out.push([pts[i], pts[(i + 1) % 4]]);
    }
    out.push([at, at + Vec3::Y * (PIN_HEIGHT * 0.65)]);
}

fn push_dashed(out: &mut Vec<[Vec3; 2]>, a: Vec3, b: Vec3, step: f32) {
    let dist = a.distance(b);
    if dist < 1e-3 {
        return;
    }
    let dashes = ((dist / step).ceil() as usize).clamp(1, 32);
    for i in (0..dashes).step_by(2) {
        let t0 = i as f32 / dashes as f32;
        let t1 = ((i + 1) as f32 / dashes as f32).min(1.0);
        out.push([a.lerp(b, t0), a.lerp(b, t1)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use engine_nav::{BakeSettings, bake};

    #[test]
    fn disconnected_islands_report_partial_and_mark_real_reached_end() {
        // Two 8x8 floor islands separated by a 4 m gap along X.
        let vertices = [
            // Island 1: x in [-10, -2], z in [-4, 4]
            Vec3::new(-10.0, 0.0, -4.0),
            Vec3::new(-10.0, 0.0, 4.0),
            Vec3::new(-2.0, 0.0, 4.0),
            Vec3::new(-2.0, 0.0, -4.0),
            // Island 2: x in [2, 10], z in [-4, 4]
            Vec3::new(2.0, 0.0, -4.0),
            Vec3::new(2.0, 0.0, 4.0),
            Vec3::new(10.0, 0.0, 4.0),
            Vec3::new(10.0, 0.0, -4.0),
        ];
        let triangles = [[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        let data = bake(&vertices, &triangles, &BakeSettings::default(), None).unwrap();
        let mut mesh = NavMesh::new(&data).unwrap();

        let mut test = NavTestPath {
            active: true,
            start: Some(Vec3::new(-8.0, 0.0, 0.0)),
            goal: Some(Vec3::new(8.0, 0.0, 0.0)),
            ..NavTestPath::default()
        };
        test.recompute(Some(&mut mesh), 1.8);
        assert_eq!(test.status, PathStatus::Partial);
        let reached = test
            .reached_end
            .expect("partial path must record reached_end");
        assert!(
            reached.x < -1.5,
            "reached_end must stop on island 1: {reached}"
        );
        assert!(test.hud.contains("Partial"), "{}", test.hud);
        assert!(test.hud.contains("blocked"), "{}", test.hud);
        assert!(
            !test.gap_lines.is_empty(),
            "partial path draws gap to target"
        );
    }

    #[test]
    fn multi_story_raycast_flags_different_floor_instead_of_claiming_same_floor_clear() {
        // Two stacked floors at y = 0 and y = 4 (unconnected), directly overlapping in XZ.
        let vertices = [
            Vec3::new(-6.0, 0.0, -6.0),
            Vec3::new(-6.0, 0.0, 6.0),
            Vec3::new(6.0, 0.0, 6.0),
            Vec3::new(6.0, 0.0, -6.0),
            Vec3::new(-6.0, 4.0, -6.0),
            Vec3::new(-6.0, 4.0, 6.0),
            Vec3::new(6.0, 4.0, 6.0),
            Vec3::new(6.0, 4.0, -6.0),
        ];
        let triangles = [[0, 1, 2], [0, 2, 3], [4, 5, 6], [4, 6, 7]];
        let data = bake(&vertices, &triangles, &BakeSettings::default(), None).unwrap();
        let mut mesh = NavMesh::new(&data).unwrap();

        let mut test = NavTestPath {
            active: true,
            start: Some(Vec3::new(-3.0, 0.0, 0.0)),
            goal: Some(Vec3::new(3.0, 4.0, 0.0)),
            ..NavTestPath::default()
        };
        test.recompute(Some(&mut mesh), 1.8);
        assert_eq!(test.status, PathStatus::Partial);
        assert!(test.different_floor);
        assert_eq!(test.raycast, Some(Raycast::Reached));
        assert!(
            test.hud.contains("target height ignored"),
            "must warn about 2D XZ height caveat: {}",
            test.hud
        );
    }
}
