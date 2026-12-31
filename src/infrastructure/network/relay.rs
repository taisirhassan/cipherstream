//! Passes on connections between peers whose routers do not let others in. This is not
//! a part of a node, but runs on its own on a machine that both peers can reach.
//!
//! It cannot read what it passes on, as peers encrypt that for each other. It does see
//! who connects to whom, and how much they send.

use super::swarm::listen_on_all;
use crate::core::{Access, DomainResult};
use crate::infrastructure::data_dir::DataDir;
use futures::StreamExt;
use libp2p::{
    PeerId, Swarm, SwarmBuilder,
    allow_block_list::{self, AllowedPeers},
    connection_limits::{self, ConnectionLimits},
    identify, identity, noise, ping, relay,
    swarm::{SwarmEvent, behaviour::toggle::Toggle},
    tcp, yamux,
};
use std::time::Duration;
use tracing::{debug, info};

use combined::{RelayBehaviour, RelayBehaviourEvent};

/// See `super::behaviour` for the reason of this module
#[allow(unreachable_code)]
mod combined {
    use super::AllowedPeers;
    use libp2p::{
        allow_block_list, connection_limits, identify, ping, relay,
        swarm::{NetworkBehaviour, behaviour::toggle::Toggle},
    };

    #[derive(NetworkBehaviour)]
    pub struct RelayBehaviour {
        // First, so that the others never hear of a connection these deny
        pub limits: connection_limits::Behaviour,
        /// Off when everybody can use the relay
        pub allowed: Toggle<allow_block_list::Behaviour<AllowedPeers>>,
        pub relay: relay::Behaviour,
        /// Tells peers how their routers let others in
        pub identify: identify::Behaviour,
        /// Closes connections to peers that went away without saying so
        pub ping: ping::Behaviour,
    }
}

const PROTOCOL_VERSION: &str = "/cipherstream/relay/1.0.0";

const MAX_CONNECTIONS: u32 = 512;
const MAX_CONNECTIONS_PER_PEER: u32 = 4;

/// Connections between peers that are passed on at a time
const MAX_CIRCUITS: usize = 256;
const MAX_CIRCUITS_PER_PEER: usize = 16;

/// How long a connection is passed on. Transfers continue with a new one.
const CIRCUIT_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// A relay, which works while [`Self::run`] does
pub struct Relay {
    swarm: Swarm<RelayBehaviour>,
    /// Keeps others from using the identity. This is dropped last.
    _data_dir: DataDir,
}

impl Relay {
    /// Listen on `port` (0 picks free ones) with the identity that is kept in `data_dir`.
    /// Those who have `access` can connect to each other.
    pub fn new(port: u16, access: &Access, data_dir: DataDir) -> DomainResult<Self> {
        let key = data_dir.identity()?;
        info!("Local peer id: {}", PeerId::from(key.public()));
        let mut swarm = SwarmBuilder::with_existing_identity(key)
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .map_err(|e| format!("Failed to build transport: {e}"))?
            .with_quic()
            .with_behaviour(|key| behaviour(key, access))
            .map_err(|e| format!("Failed to build behaviour: {e}"))?
            .build();
        listen_on_all(&mut swarm, port)?;
        Ok(Self {
            swarm,
            _data_dir: data_dir,
        })
    }

    /// Pass on connections until this is dropped
    pub async fn run(mut self) {
        loop {
            let event = self.swarm.select_next_some().await;
            self.handle_event(event);
        }
    }

    fn handle_event(&mut self, event: SwarmEvent<RelayBehaviourEvent>) {
        match event {
            SwarmEvent::NewListenAddr { address, .. } => {
                let id = *self.swarm.local_peer_id();
                info!("Relay address: {address}/p2p/{id}");
                // Without any of these, it would not offer to be a relay
                self.swarm.add_external_address(address);
            }
            SwarmEvent::ExpiredListenAddr { address, .. } => {
                self.swarm.remove_external_address(&address);
            }
            SwarmEvent::Behaviour(RelayBehaviourEvent::Relay(event)) => log_event(event),
            SwarmEvent::Behaviour(RelayBehaviourEvent::Ping(event)) => {
                if let Err(e) = event.result {
                    debug!("Closing connection to {}: {e}", event.peer);
                    self.swarm.close_connection(event.connection);
                }
            }
            _ => {}
        }
    }
}

fn behaviour(key: &identity::Keypair, access: &Access) -> RelayBehaviour {
    let limits = ConnectionLimits::default()
        .with_max_pending_incoming(Some(MAX_CONNECTIONS / 4))
        .with_max_established(Some(MAX_CONNECTIONS))
        .with_max_established_per_peer(Some(MAX_CONNECTIONS_PER_PEER));
    let mut config = relay::Config {
        max_circuits: MAX_CIRCUITS,
        max_circuits_per_peer: MAX_CIRCUITS_PER_PEER,
        max_circuit_duration: CIRCUIT_DURATION,
        // As much as it takes to transfer a file
        max_circuit_bytes: 0,
        ..relay::Config::default()
    };
    let allowed = match access {
        Access::Everyone => None,
        Access::Only(peers) => {
            // There is no need to slow down those who are trusted
            config.reservation_rate_limiters.clear();
            config.circuit_src_rate_limiters.clear();
            let mut allowed = allow_block_list::Behaviour::default();
            for peer in peers {
                allowed.allow_peer(*peer);
            }
            Some(allowed)
        }
    };
    RelayBehaviour {
        limits: connection_limits::Behaviour::new(limits),
        allowed: Toggle::from(allowed),
        relay: relay::Behaviour::new(PeerId::from(key.public()), config),
        identify: identify::Behaviour::new(identify::Config::new(
            PROTOCOL_VERSION.into(),
            key.public(),
        )),
        ping: ping::Behaviour::default(),
    }
}

fn log_event(event: relay::Event) {
    use relay::Event;
    match event {
        Event::ReservationReqAccepted {
            src_peer_id,
            renewed: false,
        } => info!("Peers can now connect to {src_peer_id}"),
        Event::CircuitReqAccepted {
            src_peer_id,
            dst_peer_id,
        } => info!("Connected {src_peer_id} to {dst_peer_id}"),
        Event::CircuitClosed {
            src_peer_id,
            dst_peer_id,
            ..
        } => info!("Disconnected {src_peer_id} from {dst_peer_id}"),
        event => debug!("{event:?}"),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::tests::{offline_node_with, wait_until};
    use super::super::{IncomingRequest, LibP2pNetworkService, PeerStatus};
    use super::*;
    use crate::protocol::{DataReply, DataRequest, Query};
    use libp2p::{Multiaddr, multiaddr::Protocol};
    use tempfile::TempDir;
    use tokio::{sync::mpsc, task::JoinHandle};

    pub struct TestRelay {
        dir: TempDir,
        port: u16,
        pub address: Multiaddr,
        task: JoinHandle<()>,
    }

    impl TestRelay {
        pub fn start(access: &Access) -> Self {
            let any = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = any.local_addr().unwrap().port();
            drop(any);
            let dir = tempfile::tempdir().unwrap();
            let data_dir = DataDir::open(dir.path()).unwrap();
            let id = PeerId::from(data_dir.identity().unwrap().public());
            let relay = Relay::new(port, access, data_dir).unwrap();
            Self {
                dir,
                port,
                address: format!("/ip4/127.0.0.1/tcp/{port}/p2p/{id}")
                    .parse()
                    .unwrap(),
                task: tokio::spawn(relay.run()),
            }
        }

        /// Have nodes use QUIC. With TCP, both of them connect to each other at the same
        /// time to get through their routers. Without routers, both sometimes succeed
        /// and wait for the other to begin. The next attempt is 10 seconds later, and
        /// callers do not wait for that.
        fn with_quic(mut self) -> Self {
            let id = self.address.pop().unwrap();
            let quic = format!("/ip4/127.0.0.1/udp/{}/quic-v1", self.port);
            self.address = quic.parse::<Multiaddr>().unwrap().with(id);
            self
        }

        async fn restart(&mut self, access: &Access) {
            self.task.abort();
            let _ = (&mut self.task).await;
            let data_dir = DataDir::open(self.dir.path()).unwrap();
            let relay = Relay::new(self.port, access, data_dir).unwrap();
            self.task = tokio::spawn(relay.run());
        }

        /// A node that uses this relay, and has room for this many connections
        pub async fn node(&self, max_connections: usize) -> LibP2pNetworkService {
            let node = offline_node_with(|config| {
                config.relays = vec![self.address.clone()];
                config.max_connections = max_connections;
            })
            .await;
            node.start(0).await.unwrap();
            node
        }
    }

    impl Drop for TestRelay {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn relayed_address(node: &LibP2pNetworkService) -> Option<Multiaddr> {
        let addresses = node.status().await.unwrap().addresses;
        let relayed = addresses.iter().find(|a| a.contains("p2p-circuit"));
        relayed.map(|address| address.parse().unwrap())
    }

    pub async fn wait_for_relay(node: &LibP2pNetworkService) -> Multiaddr {
        wait_until("the relay accepts the node", async || {
            relayed_address(node).await.is_some()
        })
        .await;
        relayed_address(node).await.unwrap()
    }

    async fn status_of(node: &LibP2pNetworkService, peer: PeerId) -> PeerStatus {
        let peers = node.peers().await.unwrap();
        let mut peers = peers.into_iter().filter(|p| p.id == peer.to_string());
        peers.next().expect("not connected")
    }

    /// Have `node` ask `other` something, over the connection they have
    async fn assert_answered(
        node: &LibP2pNetworkService,
        other: &LibP2pNetworkService,
        requests: &mut mpsc::Receiver<IncomingRequest>,
    ) {
        let answer = async {
            let Some(IncomingRequest::Data(from, _, channel)) = requests.recv().await else {
                panic!("not a request for data");
            };
            assert_eq!(from, node.local_peer_id());
            other.reply_with_data(channel, DataReply::Withdrawn);
        };
        let request = DataRequest::Search(Query::Name("".into()));
        let request = node.request_data(other.local_peer_id(), request);
        let both = async { tokio::join!(request, answer) };
        let answered = tokio::time::timeout(Duration::from_secs(20), both).await;
        let (reply, ()) = answered.expect("the request got lost");
        assert_eq!(reply.unwrap(), DataReply::Withdrawn);
    }

    #[tokio::test]
    async fn relayed_connections_are_replaced_by_direct_ones() {
        let relay = TestRelay::start(&Access::Everyone).with_quic();
        let (node, other) = (relay.node(10).await, relay.node(10).await);
        let address = wait_for_relay(&other).await;

        // Both nodes use the relay, so the peer ID is enough
        let id = other.local_peer_id();
        wait_for_relay(&node).await;
        node.connect_to_peer(Protocol::P2p(id).into())
            .await
            .unwrap();
        // Requests must not go through the relayed connection, which is being closed
        let mut requests = other.take_requests().unwrap();
        assert_answered(&node, &other, &mut requests).await;
        assert!(!status_of(&node, id).await.relayed);

        // Others need the address, but do not have to use the relay themselves
        let stranger = offline_node_with(|_| {}).await;
        stranger.start(0).await.unwrap();
        stranger.connect_to_peer(address).await.unwrap();
        let status = status_of(&stranger, id).await;
        assert!(status.connected && !status.relayed, "{status:?}");
    }

    #[tokio::test]
    async fn direct_connections_by_tcp_can_come_later() {
        let relay = TestRelay::start(&Access::Everyone);
        let (node, other) = (relay.node(10).await, relay.node(10).await);
        let address = wait_for_relay(&other).await;
        node.connect_to_peer(address).await.unwrap();
        wait_until("there is a direct connection", async || {
            !status_of(&node, other.local_peer_id()).await.relayed
        })
        .await;
    }

    #[tokio::test]
    async fn the_relay_is_used_if_there_is_no_direct_way() {
        let relay = TestRelay::start(&Access::Everyone);
        // No room for a direct connection, besides those to and through the relay
        let (node, other) = (relay.node(2).await, relay.node(2).await);
        let address = wait_for_relay(&other).await;
        let id = other.local_peer_id();
        node.connect_to_peer(address).await.unwrap();
        let status = status_of(&node, id).await;
        assert!(status.connected && status.relayed, "{status:?}");

        let mut requests = other.take_requests().unwrap();
        assert_answered(&node, &other, &mut requests).await;
    }

    #[tokio::test]
    async fn only_those_who_are_allowed_can_use_a_relay() {
        let friend = offline_node_with(|_| {}).await;
        let relay = TestRelay::start(&Access::Everyone);
        let node = relay.node(10).await;
        let address = wait_for_relay(&node).await;
        let access = Access::Only([node.local_peer_id(), friend.local_peer_id()].into());

        let mut relay = relay;
        relay.restart(&access).await;
        wait_until("the relay is gone", async || {
            relayed_address(&node).await.is_none()
        })
        .await;
        // This also shows that nodes return to a relay that was away
        wait_for_relay(&node).await;

        let stranger = offline_node_with(|_| {}).await;
        for (peer, allowed) in [(&stranger, false), (&friend, true)] {
            peer.start(0).await.unwrap();
            let connected = peer.connect_to_peer(address.clone()).await;
            assert_eq!(connected.is_ok(), allowed, "{connected:?}");
        }
    }
}
