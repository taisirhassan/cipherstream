//! Finds a way to a peer: an address that we know, a relay, or the DHT. Connections
//! through a relay are replaced by direct ones where the routers let us.

use super::super::addresses::{is_relayed, peer_id_of, relay_of};
use super::{Reply, SwarmTask};
use futures::{future::BoxFuture, stream::FuturesUnordered};
use libp2p::{
    Multiaddr, PeerId,
    core::transport::ListenerId,
    dcutr, kad,
    multiaddr::Protocol,
    relay,
    swarm::{
        ConnectionId, DialError,
        dial_opts::{DialOpts, PeerCondition},
    },
};
use std::collections::{HashMap, HashSet};
use std::time::Duration;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How long callers wait for a relayed connection to be replaced by a direct one.
/// If that works at all, it mostly does so at the first attempt, within a second or
/// two.
const DIRECT_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to wait for a relay to be ready before connecting to a peer through it
const RELAY_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 5 } else { 10 });

/// How long it takes at most until we listen on all network interfaces. Routers only
/// let others in that connect to the port from which we have connected to the relay,
/// so this has to be the one we listen on.
const LISTEN_TIME: Duration = Duration::from_millis(500);

/// How long to wait before asking a relay again
const RELAY_RETRY: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 30 });

/// Something to do later
pub(super) enum Timer {
    Reserve(PeerId),
    GiveUpSilentRelays,
    UseRelayed(PeerId, ConnectionId),
}

/// A relay that we want to be reached through
struct Relay {
    address: Multiaddr,
    /// While it passes on connections to us, or is asked to
    listener: Option<ListenerId>,
    /// Whether the user knows that this does not work
    reported: bool,
}

/// Where to look for a peer
enum Place {
    LocalNetwork,
    Relays,
    Dht,
}

/// The fastest ways come first
const EVERYWHERE: &[Place] = &[Place::LocalNetwork, Place::Relays, Place::Dht];

/// An address of a peer that is not tried until the relay is ready
struct BehindRelay {
    relay: PeerId,
    address: Multiaddr,
    since: Instant,
}

/// A peer that somebody wants to connect to. Any connection to it will do.
struct Target {
    peer_id: PeerId,
    reply: Reply<PeerId>,
    dials: HashSet<ConnectionId>,
    behind_relays: Vec<BehindRelay>,
    lookup: Option<kad::QueryId>,
    /// Where to look next if nothing comes of all these
    places: &'static [Place],
    /// Why the last attempt failed
    error: String,
}

impl Target {
    /// Whether there is anything to wait for
    fn is_underway(&self) -> bool {
        !self.dials.is_empty() || !self.behind_relays.is_empty() || self.lookup.is_some()
    }

    fn failed(&mut self, error: impl std::fmt::Display) {
        self.error = format!("Failed to connect: {error}");
    }

    /// Stop waiting for these relays
    fn give_up(&mut self, which: impl Fn(&BehindRelay) -> bool, error: &str) {
        let before = self.behind_relays.len();
        self.behind_relays.retain(|behind| !which(behind));
        if self.behind_relays.len() < before {
            self.failed(error);
        }
    }
}

/// A relayed connection that may still be replaced by a direct one
struct Upgrade {
    relayed: ConnectionId,
    waiting: Vec<Reply<PeerId>>,
}

#[derive(Default)]
pub(super) struct Connecting {
    relays: HashMap<PeerId, Relay>,
    pub(super) timers: FuturesUnordered<BoxFuture<'static, Timer>>,
    /// Attempts to connect to peers whose ID we know, whoever wants that
    pub(super) dialing: HashMap<ConnectionId, PeerId>,
    targets: Vec<Target>,
    /// Callers who gave an address, but not whose it is
    unknown: HashMap<ConnectionId, Reply<PeerId>>,
    upgrades: HashMap<PeerId, Upgrade>,
}

impl Connecting {
    pub(super) fn new(relays: Vec<Multiaddr>) -> Self {
        let relay = |address: Multiaddr| {
            let relay = Relay {
                address,
                listener: None,
                reported: false,
            };
            Some((peer_id_of(&relay.address)?, relay))
        };
        Self {
            relays: relays.into_iter().filter_map(relay).collect(),
            ..Self::default()
        }
    }

    pub(super) fn uses_relay(&self, peer_id: &PeerId) -> bool {
        self.relays.contains_key(peer_id)
    }

    fn after(&self, delay: Duration, timer: Timer) {
        self.timers.push(Box::pin(async move {
            tokio::time::sleep(delay).await;
            timer
        }));
    }

    /// Have callers wait until this connection is replaced by a direct one
    fn await_direct(&mut self, peer_id: PeerId, relayed: ConnectionId) {
        if self.upgrades.contains_key(&peer_id) {
            return;
        }
        self.after(DIRECT_TIMEOUT, Timer::UseRelayed(peer_id, relayed));
        let upgrade = Upgrade {
            relayed,
            waiting: Vec::new(),
        };
        self.upgrades.insert(peer_id, upgrade);
    }

    /// Tell a caller that there is a connection. If it is a relayed one, wait and see
    /// if there will be a better one: requests get lost when it is replaced.
    fn answer_connected(&mut self, peer_id: PeerId, reply: Reply<PeerId>) {
        match self.upgrades.get_mut(&peer_id) {
            Some(upgrade) => upgrade.waiting.push(reply),
            None => {
                let _ = reply.send(Ok(peer_id));
            }
        }
    }

    /// Let callers use the connection there is
    fn end_upgrade(&mut self, peer_id: PeerId) {
        if let Some(upgrade) = self.upgrades.remove(&peer_id) {
            for reply in upgrade.waiting {
                let _ = reply.send(Ok(peer_id));
            }
        }
    }
}

impl SwarmTask {
    /// Connect to the peer at `addr`, or if that is only a peer ID, to wherever
    /// the peer can be found
    pub(super) fn connect(&mut self, addr: Multiaddr, reply: Reply<PeerId>) {
        let Some(peer_id) = peer_id_of(&addr) else {
            return self.connect_to_unknown(addr, reply);
        };
        if peer_id == *self.swarm.local_peer_id() {
            let _ = reply.send(Err("This is the peer ID of this node itself".into()));
            return;
        }
        if self.swarm.is_connected(&peer_id) {
            return self.connecting.answer_connected(peer_id, reply);
        }

        let only_id = addr.iter().count() == 1;
        let mut target = Target {
            peer_id,
            reply,
            dials: HashSet::new(),
            behind_relays: Vec::new(),
            lookup: None,
            places: if only_id { EVERYWHERE } else { &[] },
            error: String::new(),
        };
        if !only_id {
            self.try_addresses(&mut target, vec![addr]);
        }
        self.pursue(target);
    }

    /// Connect to whoever is at this address
    fn connect_to_unknown(&mut self, addr: Multiaddr, reply: Reply<PeerId>) {
        let connected = self.connections.values().find(|connection| {
            let addr = addr.clone().with(Protocol::P2p(connection.peer_id));
            connection.dialed.as_ref() == Some(&addr)
        });
        if let Some(connection) = connected {
            return self.connecting.answer_connected(connection.peer_id, reply);
        }
        let dial = DialOpts::unknown_peer_id().address(addr);
        match self.dial(dial.allocate_new_port().build()) {
            Ok(connection_id) => {
                self.connecting.unknown.insert(connection_id, reply);
            }
            Err(e) => {
                let _ = reply.send(Err(format!("Failed to connect: {e}").into()));
            }
        }
    }

    /// Look for a peer in one place after the other until there is something to wait for
    fn pursue(&mut self, mut target: Target) {
        while !target.is_underway() {
            let Some((place, rest)) = target.places.split_first() else {
                let _ = target.reply.send(Err(target.error.into()));
                return;
            };
            target.places = rest;
            match place {
                Place::LocalNetwork => {
                    let addresses = self.local_peers.get(&target.peer_id).cloned();
                    self.try_addresses(&mut target, addresses.unwrap_or_default());
                }
                Place::Relays => {
                    let relays = self.connecting.relays.values();
                    let through = relays.map(|relay| {
                        let address = relay.address.clone().with(Protocol::P2pCircuit);
                        address.with(Protocol::P2p(target.peer_id))
                    });
                    let addresses = through.collect();
                    self.try_addresses(&mut target, addresses);
                }
                Place::Dht => self.look_up(&mut target),
            }
        }
        self.connecting.targets.push(target);
    }

    /// Change what is underway, and look elsewhere for the peers where that was all
    fn update_targets(&mut self, mut update: impl FnMut(&mut Target)) {
        for mut target in std::mem::take(&mut self.connecting.targets) {
            update(&mut target);
            self.pursue(target);
        }
    }

    fn try_addresses(&mut self, target: &mut Target, addresses: Vec<Multiaddr>) {
        let mut ready = Vec::new();
        for address in addresses {
            // To replace the relayed connection by a direct one, we have to tell the
            // peer where our router lets it in. It is the relay that knows this, so
            // first connect to that.
            let Some((relay, relay_address)) =
                relay_of(&address).filter(|(relay, _)| !self.is_identified(relay))
            else {
                ready.push(address);
                continue;
            };
            let dial = DialOpts::peer_id(relay).addresses(vec![relay_address]);
            match self.dial(dial.build()) {
                // The latter means that we are connected or dialing already
                Ok(_) | Err(DialError::DialPeerConditionFalse(_)) => {
                    target.behind_relays.push(BehindRelay {
                        relay,
                        address,
                        since: Instant::now(),
                    });
                }
                Err(e) => target.failed(e),
            }
        }
        if !target.behind_relays.is_empty() {
            let timer = Timer::GiveUpSilentRelays;
            self.connecting.after(RELAY_TIMEOUT, timer);
        }
        self.dial_target(target, ready);
    }

    pub(super) fn dial(&mut self, dial: DialOpts) -> Result<ConnectionId, DialError> {
        let connection_id = dial.connection_id();
        let peer_id = dial.get_peer_id();
        self.swarm.dial(dial)?;
        if let Some(peer_id) = peer_id {
            self.connecting.dialing.insert(connection_id, peer_id);
        }
        Ok(connection_id)
    }

    fn dial_target(&mut self, target: &mut Target, addresses: Vec<Multiaddr>) {
        if addresses.is_empty() {
            return;
        }
        let dial = DialOpts::peer_id(target.peer_id)
            // An attempt already in progress could be to addresses that do not work
            .condition(PeerCondition::Always)
            .addresses(addresses)
            // See `handle_mdns_event`
            .allocate_new_port();
        match self.dial(dial.build()) {
            Ok(connection_id) => {
                target.dials.insert(connection_id);
            }
            Err(e) => target.failed(e),
        }
    }

    fn look_up(&mut self, target: &mut Target) {
        let peer_id = target.peer_id;
        if let Ok(kademlia) = self.kademlia() {
            info!("Looking up the address of {peer_id}");
            target.lookup = Some(kademlia.get_closest_peers(peer_id));
        } else if target.error.is_empty() {
            target.error =
                format!("{peer_id} is not on the local network, so its address is needed");
        }
    }

    /// Continue connecting to a peer whose address was looked up in the DHT
    pub(super) fn finish_lookup(&mut self, query: kad::QueryId, found: &[kad::PeerInfo]) {
        let mut targets = self.connecting.targets.iter();
        let Some(index) = targets.position(|t| t.lookup == Some(query)) else {
            return;
        };
        let mut target = self.connecting.targets.swap_remove(index);
        target.lookup = None;
        match found.iter().find(|p| p.peer_id == target.peer_id) {
            Some(peer) => self.try_addresses(&mut target, peer.addrs.clone()),
            None => target.error = format!("Could not find an address of {}", target.peer_id),
        }
        self.pursue(target);
    }

    pub(super) fn has_direct_connection(&self, peer_id: &PeerId) -> bool {
        let mut connections = self.connections.values();
        connections.any(|c| c.peer_id == *peer_id && !c.relayed)
    }

    fn is_identified(&self, peer_id: &PeerId) -> bool {
        let mut connections = self.connections.values();
        connections.any(|c| c.peer_id == *peer_id && c.identified)
    }

    fn relayed_connections(&self, peer_id: &PeerId) -> Vec<ConnectionId> {
        let connections = self.connections.iter();
        let relayed = connections.filter(|(_, c)| c.peer_id == *peer_id && c.relayed);
        relayed.map(|(id, _)| *id).collect()
    }

    /// A connection was opened, by us or by the peer
    pub(super) fn connection_opened(&mut self, peer_id: PeerId, connection_id: ConnectionId) {
        self.connecting.dialing.remove(&connection_id);
        if let Some(relayed) = self.relayed_connections(&peer_id).first() {
            self.connecting.await_direct(peer_id, *relayed);
        }
        let connecting = &mut self.connecting;
        let targets = &mut connecting.targets;
        let reached: Vec<_> = targets.extract_if(.., |t| t.peer_id == peer_id).collect();
        let unknown = connecting.unknown.remove(&connection_id);
        for reply in reached.into_iter().map(|t| t.reply).chain(unknown) {
            connecting.answer_connected(peer_id, reply);
        }
        self.prefer_direct(peer_id);
    }

    pub(super) fn dial_failed(
        &mut self,
        connection_id: ConnectionId,
        peer_id: Option<PeerId>,
        error: &str,
    ) {
        self.connecting.dialing.remove(&connection_id);
        if let Some(reply) = self.connecting.unknown.remove(&connection_id) {
            let _ = reply.send(Err(format!("Failed to connect: {error}").into()));
        }
        self.update_targets(|target| {
            if target.dials.remove(&connection_id) {
                target.failed(error);
            }
        });
        if let Some(peer_id) = peer_id {
            self.relay_unreachable(peer_id, error);
        }
    }

    /// A connection was closed, but there are others to the same peer
    pub(super) fn connection_closed(&mut self, peer_id: PeerId) {
        self.prefer_direct(peer_id);
    }

    /// The last connection to a peer was closed
    pub(super) fn disconnected(&mut self, peer_id: PeerId) {
        if let Some(upgrade) = self.connecting.upgrades.remove(&peer_id) {
            for reply in upgrade.waiting {
                let _ = reply.send(Err("The peer closed the connection".into()));
            }
        }
        self.relay_unreachable(peer_id, "The relay closed the connection");
    }

    /// An attempt to connect to what may be a relay failed, or the connection was closed
    fn relay_unreachable(&mut self, relay: PeerId, error: &str) {
        let mut dialing = self.connecting.dialing.values();
        let still_trying = dialing.any(|peer_id| *peer_id == relay);
        if !still_trying && !self.swarm.is_connected(&relay) {
            self.update_targets(|target| target.give_up(|b| b.relay == relay, error));
        }
    }

    /// A peer has said what it is, which also means that this connection works in both
    /// directions
    pub(super) fn identified(&mut self, peer_id: PeerId, connection_id: ConnectionId) {
        let Some(connection) = self.connections.get_mut(&connection_id) else {
            return;
        };
        connection.identified = true;
        self.prefer_direct(peer_id);

        // It may be the relay that these are behind
        for mut target in std::mem::take(&mut self.connecting.targets) {
            let behind = &mut target.behind_relays;
            let ready = behind.extract_if(.., |b| b.relay == peer_id);
            let addresses = ready.map(|b| b.address).collect();
            self.dial_target(&mut target, addresses);
            self.pursue(target);
        }
    }

    /// Once there is a direct connection to a peer, close the relayed ones, as requests
    /// would go through any of them. Callers have to wait until they are closed.
    fn prefer_direct(&mut self, peer_id: PeerId) {
        let mut connections = self.connections.values();
        // The peer knows of a connection if it has identified itself there
        if !connections.any(|c| c.peer_id == peer_id && !c.relayed && c.identified) {
            return;
        }
        let relayed = self.relayed_connections(&peer_id);
        if relayed.is_empty() {
            self.connecting.end_upgrade(peer_id);
        }
        for connection_id in relayed {
            self.swarm.close_connection(connection_id);
        }
    }

    pub(super) fn handle_hole_punching_event(&mut self, event: dcutr::Event) {
        let peer_id = event.remote_peer_id;
        match event.result {
            Ok(_) => info!("Connected directly to {peer_id}, without the relay"),
            Err(e) if self.has_direct_connection(&peer_id) => {
                debug!("Connected directly to {peer_id}, though not like this: {e}");
            }
            // This is tried once for each of them
            Err(e) if self.relayed_connections(&peer_id).len() > 1 => {
                debug!("One attempt to connect directly to {peer_id} failed: {e}");
            }
            Err(e) => {
                info!("There is no direct way to {peer_id}, so the relay is used: {e}");
                self.connecting.end_upgrade(peer_id);
            }
        }
    }

    pub(super) fn handle_timer(&mut self, timer: Timer) {
        match timer {
            Timer::Reserve(relay) => self.reserve(relay),
            Timer::GiveUpSilentRelays => {
                let silent = |b: &BehindRelay| b.since.elapsed() >= RELAY_TIMEOUT;
                self.update_targets(|t| t.give_up(silent, "The relay does not answer"));
            }
            Timer::UseRelayed(peer_id, connection_id) => {
                let upgrade = self.connecting.upgrades.get(&peer_id);
                if upgrade.is_some_and(|u| u.relayed == connection_id) {
                    debug!("There is no direct connection to {peer_id} yet");
                    self.connecting.end_upgrade(peer_id);
                }
            }
        }
    }

    /// Have the relays pass on connections to us, now that we listen ourselves
    pub(super) fn use_relays(&mut self) {
        for relay in self.connecting.relays.keys() {
            // DHT traffic must not use up the connections to relays
            self.swarm.behaviour_mut().limits.bypass_peer_id(relay);
            self.connecting.after(LISTEN_TIME, Timer::Reserve(*relay));
        }
    }

    fn reserve(&mut self, relay_id: PeerId) {
        let Some(relay) = self.connecting.relays.get_mut(&relay_id) else {
            return;
        };
        let address = relay.address.clone().with(Protocol::P2pCircuit);
        match self.swarm.listen_on(address) {
            Ok(listener) => relay.listener = Some(listener),
            Err(e) => {
                debug!("Cannot listen through {}: {e}", relay.address);
                self.reserve_later(relay_id);
            }
        }
    }

    /// Relays that went away can come back
    pub(super) fn listener_closed(&mut self, listener: ListenerId) {
        let mut relays = self.connecting.relays.iter();
        if let Some((id, _)) = relays.find(|(_, r)| r.listener == Some(listener)) {
            self.reserve_later(*id);
        }
    }

    fn reserve_later(&mut self, relay_id: PeerId) {
        let Some(relay) = self.connecting.relays.get_mut(&relay_id) else {
            return;
        };
        relay.listener = None;
        if !relay.reported {
            relay.reported = true;
            warn!(
                "The relay {} cannot be reached, or does not accept this node. Trying again \
                 every {RELAY_RETRY:?}",
                relay.address
            );
        }
        let timer = Timer::Reserve(relay_id);
        self.connecting.after(RELAY_RETRY, timer);
    }

    pub(super) fn handle_relay_event(&mut self, event: relay::client::Event) {
        if let relay::client::Event::ReservationReqAccepted {
            relay_peer_id,
            renewal: false,
            ..
        } = event
            && let Some(relay) = self.connecting.relays.get_mut(&relay_peer_id)
        {
            relay.reported = false;
            info!("Peers can connect through the relay {}", relay.address);
        }
    }

    /// Where peers can connect to us, as far as we know. The first ones are the best.
    pub(super) fn own_addresses(&self) -> Vec<Multiaddr> {
        let local_peer_id = *self.swarm.local_peer_id();
        // What a relay says about its own addresses is not always right. We know one
        // that works, which is among the external ones.
        let listeners = self.swarm.listeners().filter(|addr| !is_relayed(addr));
        let mut addresses: Vec<Multiaddr> = listeners
            .chain(self.swarm.external_addresses())
            .filter_map(|addr| addr.clone().with_p2p(local_peer_id).ok())
            .collect();
        addresses.sort_by_key(|addr| {
            let udp = addr.iter().any(|part| matches!(part, Protocol::Udp(_)));
            (is_relayed(addr), udp)
        });
        addresses
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::behaviour::build_swarm;
    use super::super::super::relay::tests::{TestRelay, wait_for_relay};
    use super::super::NetworkCommand;
    use super::*;
    use crate::core::{Access, DomainResult};
    use crate::infrastructure::config::AppConfig;
    use libp2p::{Swarm, identity, noise, swarm::dummy, tcp, yamux};
    use tokio::sync::{broadcast, mpsc, oneshot};

    fn free_port() -> u16 {
        let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        any.local_addr().unwrap().port()
    }

    /// The address of something that accepts connections, but never says a word
    fn silent_relay() -> Multiaddr {
        let mut swarm: Swarm<dummy::Behaviour> = libp2p::SwarmBuilder::with_new_identity()
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .unwrap()
            .with_behaviour(|_| dummy::Behaviour)
            .unwrap()
            .build();
        let address = format!("/ip4/127.0.0.1/tcp/{}", free_port());
        let address: Multiaddr = address.parse().unwrap();
        swarm.listen_on(address.clone()).unwrap();
        let id = *swarm.local_peer_id();
        tokio::spawn(async move {
            loop {
                futures::StreamExt::select_next_some(&mut swarm).await;
            }
        });
        address.with(Protocol::P2p(id))
    }

    /// Connect to a peer by its ID with a node that uses these relays, and that has
    /// seen the peer on the local network, at an address where it no longer is
    async fn connect(peer_id: PeerId, relays: Vec<Multiaddr>) -> DomainResult<PeerId> {
        let mut config = AppConfig::default();
        config.network.stay_local();
        config.network.local_discovery = false;
        let swarm = build_swarm(&config.network, identity::Keypair::generate_ed25519()).unwrap();
        let (events, _) = broadcast::channel(1);
        let mut task = SwarmTask::new(swarm, relays, events, mpsc::channel(1).0, None);
        let gone = format!("/ip4/127.0.0.1/tcp/{}", free_port());
        task.local_peers
            .insert(peer_id, vec![gone.parse().unwrap()]);

        let (commands, command_rx) = mpsc::unbounded_channel();
        tokio::spawn(task.run(command_rx));
        let (reply, outcome) = oneshot::channel();
        let address = Protocol::P2p(peer_id).into();
        commands
            .send(NetworkCommand::Connect(address, reply))
            .unwrap();
        outcome.await.unwrap()
    }

    #[tokio::test]
    async fn peers_are_looked_for_wherever_they_can_be() {
        let relay = TestRelay::start(&Access::Everyone);
        let node = relay.node(10).await;
        wait_for_relay(&node).await;
        let relays = vec![silent_relay(), relay.address.clone()];
        let id = node.local_peer_id();
        assert_eq!(connect(id, relays).await.unwrap(), id);
    }

    #[tokio::test]
    async fn a_silent_relay_is_given_up() {
        let connected = connect(PeerId::random(), vec![silent_relay()]);
        let connected = tokio::time::timeout(RELAY_TIMEOUT * 4, connected).await;
        let error = connected.unwrap().unwrap_err().to_string();
        assert!(error.contains("The relay does not answer"), "{error}");
    }
}
