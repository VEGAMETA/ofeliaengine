//! In-process peers on the player's normal networking driver (ADR 0106).
use super::{Backend, HostOptions, NetConfig, NetDrive, NetState, Network, PortMapper};
use engine_ecs::World;
use engine_net_transport::memory::{LinkConditions, MemoryNetwork, MemorySocket, NetworkStats};
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

pub(super) struct Link {
    network: MemoryNetwork,
    addr: SocketAddr,
}

impl Backend for Link {
    type Socket = MemorySocket;
    fn bind(&self, _port: u16) -> Result<MemorySocket, String> {
        Ok(self.network.bind(self.addr))
    }
    fn addresses(&self, _port: u16) -> Vec<SocketAddr> {
        vec![self.addr]
    }
    fn mapper(&self, _port: u16) -> Option<PortMapper> {
        None
    }
}

/// One isolated peer's game logic. The host is peer zero.
pub trait PreviewGame {
    /// Supply input through [Network::set_input] before each virtual frame.
    fn input(&mut self, world: &mut World);
    /// Shared simulation. Clients can replay this tick during reconciliation.
    fn tick(&mut self, world: &mut World, dt: f32);
}

/// Statistics of a guest, sampled without advancing the simulation.
#[derive(Clone, Copy, Debug)]
pub struct PreviewStats {
    /// Next prediction tick.
    pub tick: u32,
    /// Received the first usable snapshot.
    pub synced: bool,
    /// Snapshot, clock and prediction counters.
    pub client: engine_net::ClientStats,
    /// Transport statistics after the handshake.
    pub connection: Option<engine_net_transport::ConnectionStats>,
}

struct Peer {
    world: World,
    drive: Box<dyn NetDrive>,
    game: Box<dyn PreviewGame>,
}

/// A listen server and one to three guests in private worlds, driven by virtual time.
/// Dropping the preview releases every endpoint, game and world. No system ports are bound.
pub struct NetworkPreview {
    network: MemoryNetwork,
    peers: Vec<Peer>,
    start: Instant,
    frame: u64,
    hz: f64,
}

impl NetworkPreview {
    /// Build a session on a perfect link. Set conditions before the first step to
    /// include the handshake. The factory initializes a separate game on each peer.
    pub fn new(
        config: &NetConfig,
        hz: f64,
        players: usize,
        seed: u64,
        mut make: impl FnMut(usize, &mut World) -> Box<dyn PreviewGame>,
    ) -> Result<Self, String> {
        if !(2..=4).contains(&players) || !(1.0..=1000.0).contains(&hz) {
            return Err("Expected 2 to 4 players at 1 to 1000 Hz".into());
        }
        let network = MemoryNetwork::new(seed);
        let start = Instant::now();
        let mut peers = Vec::<Peer>::with_capacity(players);
        for i in 0..players {
            let link = Link {
                network: network.clone(),
                addr: SocketAddr::from((Ipv4Addr::LOCALHOST, 27015 + i as u16)),
            };
            let mut drive = config.make_driver(hz, Some(link));
            let mut world = World::new();
            let mut net = config.network();
            if let Some(host) = peers.first_mut() {
                let invite = host
                    .world
                    .resource_mut::<Network>()
                    .and_then(Network::invite)
                    .ok_or("Could not create a local invite")?;
                net.join(&invite);
            } else {
                net.host(HostOptions {
                    max_players: (players - 1) as u16,
                    map_port: false,
                    ..HostOptions::default()
                });
            }
            world.insert_resource(net);
            drive.begin_frame(&mut world, start);
            if !(drive.is_client()
                || matches!(
                    world.resource::<Network>().map(Network::state),
                    Some(NetState::Hosting { .. })
                ))
            {
                return Err(format!("Could not start local player {}", i + 1));
            }
            let game = make(i, &mut world);
            peers.push(Peer { world, drive, game });
        }
        Ok(Self {
            network,
            peers,
            start,
            frame: 0,
            hz,
        })
    }

    /// Update both directions on every simulated connection. In-flight datagrams keep their due dates.
    pub fn set_conditions(&self, conditions: LinkConditions) {
        self.network.set_default_conditions(conditions);
    }
    /// Global simulated datagram counts.
    pub fn traffic(&self) -> NetworkStats {
        self.network.stats()
    }
    /// Host ticks per second of virtual time.
    pub fn tick_rate(&self) -> f64 {
        self.hz
    }
    /// Number of players including the host.
    pub fn players(&self) -> usize {
        self.peers.len()
    }
    /// Inspect a peer without borrowing the live game or editor scene.
    pub fn world(&self, index: usize) -> Option<&World> {
        self.peers.get(index).map(|p| &p.world)
    }
    /// Client-side metrics. Absent for the host and disconnected peers.
    pub fn guest(&self, index: usize) -> Option<PreviewStats> {
        self.peers.get(index)?.drive.client_stats()
    }

    /// One host tick and one client frame per guest. Wall time spent paused is ignored.
    pub fn step(&mut self) {
        engine_profiler::zone!("net::preview::step");
        let now = self.start + Duration::from_secs_f64(self.frame as f64 / self.hz);
        self.frame += 1;
        for (i, Peer { world, drive, game }) in self.peers.iter_mut().enumerate() {
            drive.begin_frame(world, now);
            if i == 0
                && matches!(
                    world.resource::<Network>().map(Network::state),
                    Some(NetState::Hosting { .. })
                )
            {
                game.input(world);
                drive.host_tick_start(world, now);
                game.tick(world, (1.0 / self.hz) as f32);
                drive.host_tick_end(world, now);
            } else if drive.is_client() {
                game.input(world);
                drive.client_frame(world, now, &mut |w, dt| game.tick(w, dt));
            }
        }
    }
}
