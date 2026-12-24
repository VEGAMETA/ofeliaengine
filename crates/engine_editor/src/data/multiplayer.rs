//! E14.9. Only a visible, running panel advances the private worlds.
use super::{Action, Panel, Row};
use engine_app::{NetConfig, NetEvent, NetInput, NetState, Network, NetworkPreview, PreviewGame};
use engine_ecs::{QueryState, World, bytemuck, reflect_component};
use engine_net::{NetSchema, Replicated};
use engine_net_transport::memory::LinkConditions;
use engine_reflect::Reflect;
use std::fmt::Write as _;
use std::time::{Duration, Instant};

type Factory = fn(usize) -> Result<NetworkPreview, String>;

const LINKS: [(&str, LinkConditions); 5] = [
    ("LAN", LinkConditions::PERFECT),
    (
        "Wi-Fi",
        LinkConditions::new(Duration::from_millis(20), Duration::from_millis(15), 0.02),
    ),
    (
        "WAN",
        LinkConditions::new(Duration::from_millis(80), Duration::from_millis(25), 0.05),
    ),
    (
        "Reordering",
        LinkConditions {
            reorder: 0.2,
            duplicate: 0.05,
            ..LinkConditions::new(Duration::from_millis(40), Duration::from_millis(10), 0.0)
        },
    ),
    (
        "Outage",
        LinkConditions {
            loss: 1.0,
            ..LinkConditions::PERFECT
        },
    ),
];

pub(crate) struct Multiplayer {
    pub(crate) panel: Panel,
    factory: Factory,
    label: &'static str,
    players: usize,
    session: Option<NetworkPreview>,
    paused: bool,
    last: Option<Instant>,
    credit: f64,
}

impl Default for Multiplayer {
    fn default() -> Self {
        Self {
            panel: Panel {
                live: true,
                heading: ["Player / tick", "RTT / loss", "Corrections / held frames"],
                ..Panel::default()
            },
            factory: probe,
            label: "Movement test",
            players: 2,
            session: None,
            paused: false,
            last: None,
            credit: 0.0,
        }
    }
}

impl Multiplayer {
    pub(crate) fn configure(&mut self, make: Factory) {
        self.factory = make;
        self.label = "Project";
        self.stop();
        self.open();
    }

    pub(crate) fn open(&mut self) {
        if self.panel.sources.is_empty() {
            self.panel.sources = LINKS.iter().map(|(name, _)| String::from(*name)).collect();
            self.panel.source = Some(0);
        }
        self.refresh();
    }

    fn stop(&mut self) {
        self.session = None;
        self.paused = false;
        self.last = None;
        self.credit = 0.0;
        self.panel.replace(Vec::new());
    }

    fn link(&self) -> LinkConditions {
        LINKS[self.panel.source.unwrap_or_default()].1
    }

    // Project callbacks run inside the editor. Discard a failed session
    // instead of resuming partially updated worlds.
    fn guarded(&mut self, run: impl FnOnce(&mut Self)) {
        if let Err(reason) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(self))) {
            self.stop();
            self.refresh();
            self.panel.error = true;
            let message = reason
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| reason.downcast_ref::<&str>().copied())
                .unwrap_or("game hook failed");
            self.panel.note = format!("Preview stopped: {message}");
        }
    }

    pub(crate) fn act(&mut self, action: Action) {
        self.guarded(|this| this.handle(action));
    }

    pub(crate) fn step(&mut self) {
        if self.session.is_none() {
            self.act(Action::Button(0));
        }
        if self.session.is_some() {
            self.act(Action::Button(2));
        }
    }

    fn handle(&mut self, action: Action) {
        match action {
            Action::Source(i) if i < LINKS.len() => {
                self.panel.source = Some(i);
                if let Some(session) = &self.session {
                    session.set_conditions(self.link());
                }
            }
            Action::Button(i) if self.session.is_none() => match i {
                0 => match (self.factory)(self.players) {
                    Ok(session) if session.players() == self.players => {
                        session.set_conditions(self.link());
                        self.panel.replace(
                            (0..self.players)
                                .map(|_| {
                                    Row::new(
                                        String::with_capacity(48),
                                        String::with_capacity(40),
                                        String::with_capacity(48),
                                        false,
                                    )
                                })
                                .collect(),
                        );
                        self.panel.selected = Some(1);
                        self.session = Some(session);
                        self.last = None;
                    }
                    result => {
                        self.panel.error = true;
                        self.panel.note = result
                            .err()
                            .unwrap_or_else(|| "Preview returned a different player count".into());
                        return;
                    }
                },
                1 => self.players = (self.players - 1).max(2),
                2 => self.players = (self.players + 1).min(4),
                _ => return,
            },
            Action::Button(0) => self.stop(),
            Action::Button(1) => {
                self.paused = !self.paused;
                self.last = None;
            }
            Action::Button(2) => {
                self.paused = true;
                self.last = None;
                if let Some(session) = &mut self.session {
                    session.step();
                }
            }
            Action::Row(i) if i < self.panel.rows.len() => self.panel.selected = Some(i),
            _ => return,
        }
        self.refresh();
    }

    pub(crate) fn update(&mut self, visible: bool, now: Instant) {
        if self.session.is_some() && !self.paused {
            self.guarded(|this| this.advance(visible, now));
        }
    }

    fn advance(&mut self, visible: bool, now: Instant) {
        let Some(session) = &mut self.session else {
            return;
        };
        if !visible {
            self.paused = true;
            self.last = None;
            self.refresh();
            return;
        }
        let Some(last) = self.last.replace(now) else {
            return;
        };
        self.credit = (self.credit
            + now.saturating_duration_since(last).as_secs_f64() * session.tick_rate())
        .min(8.0);
        if self.credit < 1.0 {
            return;
        }
        while self.credit >= 1.0 {
            session.step();
            self.credit -= 1.0;
        }
        self.refresh();
    }

    fn refresh(&mut self) {
        let link = self.link();
        let p = &mut self.panel;
        p.buttons = if self.session.is_none() {
            &["Start", "− Player", "+ Player"]
        } else if self.paused {
            &["Stop", "Resume", "Step"]
        } else {
            &["Stop", "Pause", "Step"]
        };
        p.title.clear();
        p.note.clear();
        p.error = false;
        let _ = write!(
            p.title,
            "{}   •   {} players   •   {} ms one way + 0–{} ms jitter   •   {:.0}% loss   •   {:.0}% reorder   •   {:.0}% duplicate",
            self.label,
            self.players,
            link.latency.as_millis(),
            link.jitter.as_millis(),
            link.loss * 100.0,
            link.reorder * 100.0,
            link.duplicate * 100.0
        );
        let Some(s) = &self.session else {
            p.note.push_str("One host and up to three guests in private worlds. Select a link before or during a run.");
            return;
        };
        let traffic = s.traffic();
        let _ = write!(
            p.title,
            "   •   {:.0} Hz{}",
            s.tick_rate(),
            if self.paused { "   •   Paused" } else { "" }
        );
        for (i, row) in p.rows.iter_mut().enumerate() {
            let [a, b, c] = &mut row.cells;
            a.clear();
            b.clear();
            c.clear();
            row.warning = false;
            if i == 0 {
                if let Some(net) = s.world(0).and_then(World::resource::<Network>) {
                    let _ = write!(a, "Host   /   {}", net.tick());
                    if let NetState::Hosting { players } = net.state() {
                        let _ = write!(b, "{players} joined");
                    } else {
                        b.push_str("Offline");
                    }
                }
                let _ = write!(c, "{} sent / {} lost", traffic.sent, traffic.lost);
            } else if let Some(g) = s.guest(i) {
                let _ = write!(a, "Guest {i}   /   {}", g.tick);
                if let Some(conn) = g.connection.filter(|_| g.synced) {
                    let _ = write!(
                        b,
                        "{:.1} ms / {:.1}%",
                        conn.rtt.as_secs_f64() * 1e3,
                        conn.packet_loss * 100.0
                    );
                } else {
                    b.push_str("Connecting…");
                }
                let st = g.client;
                row.warning = st.decode_errors > 0;
                let _ = write!(c, "{} / {}", st.mispredictions, st.interp_starved);
                if p.selected == Some(i) {
                    let _ = write!(
                        p.note,
                        "{} snaps  {} errors  {:.2}t delay  {} extrap  {} replayed",
                        st.snapshots,
                        st.decode_errors,
                        st.interp_delay,
                        st.extrapolated,
                        st.resimulated_ticks
                    );
                }
            } else {
                let _ = write!(a, "Guest {i}");
                b.push_str("Disconnected");
                row.warning = true;
            }
        }
        if p.note.is_empty() {
            p.note.push_str("Traffic totals cover all links. Select a connected guest for prediction and interpolation details.");
        }
    }
}

// A moving pawn per player, exercising ownership, prediction and snapshots
// even when the editor has no game-specific preview factory.
#[derive(Clone, Copy, Debug, Default, Reflect, bytemuck::Pod, bytemuck::Zeroable)]
#[bytemuck(crate = "engine_ecs::bytemuck")]
#[repr(C)]
struct ProbePosition {
    #[reflect(net_quantum = 0.001)]
    x: f32,
}
reflect_component!(pod ProbePosition);

struct Probe {
    host: bool,
    phase: u32,
    motion: QueryState<(&'static NetInput<f32>, &'static mut ProbePosition)>,
}

fn probe(players: usize) -> Result<NetworkPreview, String> {
    let config = NetConfig::new::<f32>(|| NetSchema::new(0x0f1e_1409).replicate::<ProbePosition>());
    NetworkPreview::new(&config, 64.0, players, 1409, |i, world| {
        if i == 0 {
            let pawn = world.spawn((Replicated::new(), ProbePosition::default()));
            if let Some(n) = world.resource_mut::<Network>() {
                n.set_local_pawn(Some(pawn));
            }
        }
        Box::new(Probe {
            host: i == 0,
            phase: i as u32 * 32,
            motion: QueryState::new(world),
        })
    })
}

impl PreviewGame for Probe {
    fn input(&mut self, world: &mut World) {
        self.phase = (self.phase + 1) % 256;
        if let Some(net) = world.resource_mut::<Network>() {
            net.set_input(&if self.phase < 128 { 2.0f32 } else { -2.0 });
        }
    }
    fn tick(&mut self, world: &mut World, dt: f32) {
        if self.host {
            let mut joined = [None; 3];
            if let Some(net) = world.resource_mut::<Network>() {
                for (slot, id) in joined.iter_mut().zip(net.events().filter_map(|e| {
                    if let NetEvent::PlayerJoined(id) = e {
                        Some(id)
                    } else {
                        None
                    }
                })) {
                    *slot = Some(id);
                }
            }
            for id in joined.into_iter().flatten() {
                let pawn = world.spawn((Replicated::new(), ProbePosition::default()));
                if let Some(net) = world.resource_mut::<Network>() {
                    net.give(pawn, Some(id));
                }
            }
        }
        self.motion
            .for_each(world, |(input, pos)| pos.x += input.input * dt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn multiplayer_project_error_stays_in_dock() {
        let mut dock = Multiplayer::default();
        dock.configure(|_| Err("missing scenario".into()));
        dock.act(Action::Button(0));
        assert!(dock.session.is_none() && dock.panel.error);
        assert!(dock.panel.note.contains("missing scenario"));
    }

    #[test]
    fn multiplayer_four_worlds_predict_hold_recover_and_restart() -> Result<(), String> {
        let mut dock = Multiplayer::default();
        dock.open();
        dock.act(Action::Button(2));
        dock.act(Action::Button(2));
        dock.act(Action::Button(0));
        let s = dock.session.as_mut().ok_or("start")?;
        for _ in 0..96 {
            s.step();
        }
        for i in 1..4 {
            let stats = s.guest(i).ok_or("guest")?;
            assert!(stats.synced && stats.client.confirmed > 0, "{stats:?}");
            let w = s.world(i).ok_or("world")?;
            let mut count = 0;
            let mut predicted = 0;
            for arch in w.archetypes() {
                for chunk in 0..arch.chunk_count() {
                    for &entity in arch.chunk_entities(chunk) {
                        if let Some(pos) = w.get::<ProbePosition>(entity) {
                            count += 1;
                            if w.has::<engine_app::Predicted>(entity) {
                                predicted += 1;
                                assert!(pos.x.is_finite());
                            }
                        }
                    }
                }
            }
            assert_eq!((count, predicted), (4, 1));
        }
        let start = Instant::now();
        dock.update(true, start);
        dock.act(Action::Source(4));
        for n in 1..=4 {
            dock.update(true, start + Duration::from_millis(n * 125));
        }
        let s = dock.session.as_ref().ok_or("outage")?;
        assert!(s.traffic().lost > 0 && s.guest(2).ok_or("peer")?.client.interp_starved > 0);
        let before = s.traffic();
        dock.update(false, start);
        dock.update(true, start + Duration::from_secs(60));
        assert_eq!(dock.session.as_ref().ok_or("pause")?.traffic(), before);
        dock.act(Action::Button(2));
        assert!(dock.session.as_ref().ok_or("step")?.traffic().sent > before.sent);
        dock.act(Action::Source(0));
        dock.act(Action::Button(1));
        let time = start + Duration::from_secs(61);
        dock.update(true, time);
        dock.update(true, time + Duration::from_secs(10));
        let s = dock.session.as_mut().ok_or("resume")?;
        let tick = s
            .world(0)
            .and_then(World::resource::<Network>)
            .ok_or("net")?
            .tick();
        assert_eq!(tick, 96 + 32 + 1 + 8);
        for _ in 0..96 {
            s.step();
        }
        assert!(s.guest(3).ok_or("recovered")?.client.snapshots > 150);
        dock.act(Action::Button(0));
        assert!(dock.session.is_none());
        dock.act(Action::Button(0));
        assert_eq!(dock.session.as_ref().ok_or("restart")?.traffic().lost, 0);
        Ok(())
    }
}
