//! Which protocols a node speaks, and how much of them it allows.

use super::addresses::peer_id_of;
use crate::core::DomainResult;
use crate::infrastructure::config::NetworkConfig;
use crate::protocol::{
    CHUNKS_AT_ONCE, DATA_PROTOCOL, MAX_COPIED, MAX_DOWNLOADS, MAX_OFFERS, MessageCodec,
    OFFER_PROTOCOL,
};
use libp2p::{
    Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder,
    connection_limits::{self, ConnectionLimits},
    dcutr, gossipsub, identify, identity, kad, mdns, noise, ping, relay, request_response, tcp,
    upnp, yamux,
};
use std::time::Duration;
use tracing::{info, warn};

pub use combined::{CipherStreamBehaviour, CipherStreamBehaviourEvent};

// The derive generates code that recent compilers report as unreachable. A lint
// attribute on the struct does not reach that code, but one on a module does.
#[allow(unreachable_code)]
mod combined {
    use super::{Kademlia, Requests};
    use crate::protocol::{DataReply, DataRequest, Offer, OfferReply};
    use libp2p::{
        connection_limits, dcutr, gossipsub, identify, mdns, ping, relay,
        swarm::{NetworkBehaviour, behaviour::toggle::Toggle},
        upnp,
    };

    /// Network behavior combining all libp2p protocols including advanced features
    #[derive(NetworkBehaviour)]
    pub struct CipherStreamBehaviour {
        // First, so that the others never hear of a connection this one denies
        pub limits: connection_limits::Behaviour,
        pub gossipsub: gossipsub::Behaviour,
        pub identify: identify::Behaviour,
        /// Closes connections to peers that went away without saying so
        pub ping: ping::Behaviour,
        pub offers: Requests<Offer, OfferReply>,
        pub data: Requests<DataRequest, DataReply>,
        /// Connects to peers through relays, and lets them connect to us
        pub relay_client: relay::client::Behaviour,
        /// Replaces connections through relays by direct ones, if possible
        pub hole_punching: dcutr::Behaviour,
        /// Off when `port_mapping` is not configured
        pub port_mapping: Toggle<upnp::tokio::Behaviour>,
        /// Off when `local_discovery` is not configured
        pub mdns: Toggle<mdns::tokio::Behaviour>,
        /// Off when no bootstrap peers are configured
        pub kademlia: Toggle<Kademlia>,
    }
}

pub(super) type Kademlia = kad::Behaviour<kad::store::MemoryStore>;
type Requests<Request, Response> = request_response::Behaviour<MessageCodec<Request, Response>>;

/// Tells peers that we run CipherStream
pub(super) const PROTOCOL_VERSION: &str = "/cipherstream/1.0.0";

/// Two peers that dial each other at the same time end up with two connections. If
/// they do so through a relay, they need room for the direct ones as well.
const MAX_CONNECTIONS_PER_PEER: u32 = 4;

/// File offers that are unanswered or being transferred, per connection. There
/// are some in both directions, and those that were cancelled take a moment to
/// be answered.
const MAX_OFFER_STREAMS: usize = 4 * MAX_OFFERS;

/// An offer is only answered at the end of the transfer. It fails earlier if the
/// connection does.
const OFFER_TIMEOUT: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Requests for data in progress per connection, each of which can hold a file
/// chunk in memory. This has to suffice for the downloads in both directions,
/// and for cancelling as many offers as there can be. All downloads can be from
/// the same peer if our user has asked for some of the files. So can those for the
/// copies of folders.
pub(super) const MAX_DATA_STREAMS: usize =
    2 * ((MAX_DOWNLOADS + MAX_COPIED) * CHUNKS_AT_ONCE + MAX_OFFERS);

const DATA_TIMEOUT: Duration = Duration::from_secs(60);

/// Set up a swarm that does not listen or connect to anybody yet
pub(super) fn build_swarm(
    config: &NetworkConfig,
    local_key: identity::Keypair,
) -> DomainResult<Swarm<CipherStreamBehaviour>> {
    let swarm = SwarmBuilder::with_existing_identity(local_key)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )
        .map_err(|e| format!("Failed to build transport: {}", e))?
        // Gets through more home routers than TCP does
        .with_quic()
        // Needed to dial /dnsaddr and /dns addresses such as the bootstrap peers
        .with_dns()
        .map_err(|e| format!("Failed to set up DNS: {}", e))?
        // What goes through a relay is encrypted for the peer behind it
        .with_relay_client(noise::Config::new, yamux::Config::default)
        .map_err(|e| format!("Failed to build relay transport: {}", e))?
        .with_behaviour(|local_key, relay_client| {
            CipherStreamBehaviour::new(config, local_key, relay_client)
        })
        .map_err(|e| format!("Failed to build behaviour: {}", e))?
        .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(30)))
        .build();
    Ok(swarm)
}

impl CipherStreamBehaviour {
    fn new(
        config: &NetworkConfig,
        local_key: &identity::Keypair,
        relay_client: relay::client::Behaviour,
    ) -> DomainResult<Self> {
        let local_peer_id = PeerId::from(local_key.public());

        let identify = identify::Behaviour::new(identify::Config::new(
            PROTOCOL_VERSION.to_string(),
            local_key.public(),
        ));
        let mdns = config
            .local_discovery
            .then(|| mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer_id))
            .transpose()
            .map_err(|e| format!("Failed to create mDNS: {}", e))?;
        // Without bootstrap peers it has to be off: a local peer could still link
        // us to the global DHT.
        let dht_enabled = !config.bootstrap_peers.is_empty();
        let kademlia = dht_enabled.then(|| join_dht(local_peer_id, &config.bootstrap_peers));
        let upnp = config.port_mapping.then(upnp::tokio::Behaviour::default);

        Ok(Self {
            limits: limit_connections(config.max_connections),
            gossipsub: gossipsub(local_key)?,
            identify,
            ping: ping::Behaviour::default(),
            offers: requests(OFFER_PROTOCOL, OFFER_TIMEOUT, MAX_OFFER_STREAMS),
            data: requests(DATA_PROTOCOL, DATA_TIMEOUT, MAX_DATA_STREAMS),
            relay_client,
            hole_punching: dcutr::Behaviour::new(local_peer_id),
            port_mapping: upnp.into(),
            mdns: mdns.into(),
            kademlia: kademlia.into(),
        })
    }
}

fn gossipsub(local_key: &identity::Keypair) -> DomainResult<gossipsub::Behaviour> {
    let config = gossipsub::ConfigBuilder::default()
        .heartbeat_interval(Duration::from_secs(10))
        .validation_mode(gossipsub::ValidationMode::Strict)
        .build()
        .map_err(|e| format!("Failed to build gossipsub config: {}", e))?;
    let author = gossipsub::MessageAuthenticity::Signed(local_key.clone());
    Ok(gossipsub::Behaviour::new(author, config)
        .map_err(|e| format!("Failed to create gossipsub: {}", e))?)
}

/// One of the protocols for file transfers, which both sides can start
fn requests<Request, Response>(
    protocol: &'static str,
    timeout: Duration,
    max_streams: usize,
) -> Requests<Request, Response>
where
    MessageCodec<Request, Response>:
        request_response::Codec<Protocol = StreamProtocol> + Clone + Send + 'static,
{
    let full = request_response::ProtocolSupport::Full;
    Requests::new(
        [(StreamProtocol::new(protocol), full)],
        request_response::Config::default()
            .with_request_timeout(timeout)
            .with_max_concurrent_streams(max_streams),
    )
}

/// Configure the Kademlia DHT for global peer routing
fn join_dht(local_peer_id: PeerId, bootstrap_peers: &[String]) -> Kademlia {
    let mut kademlia = Kademlia::new(local_peer_id, kad::store::MemoryStore::new(local_peer_id));

    // Set Kademlia to server mode to respond to DHT queries
    kademlia.set_mode(Some(kad::Mode::Server));

    for addr in bootstrap_peers {
        match addr.parse::<Multiaddr>().map(|a| (peer_id_of(&a), a)) {
            Ok((Some(peer_id), addr)) => {
                kademlia.add_address(&peer_id, addr);
                info!("Added Kademlia bootstrap peer: {}", peer_id);
            }
            Ok((None, _)) => warn!("Ignoring bootstrap peer without a peer ID: {addr}"),
            Err(e) => warn!("Ignoring invalid bootstrap peer {addr}: {e}"),
        }
    }
    kademlia
}

/// Allow `max` connections, keeping a quarter of them for peers we chose to dial
fn limit_connections(max: usize) -> connection_limits::Behaviour {
    let max = u32::try_from(max).unwrap_or(u32::MAX);
    let max_incoming = max - max / 4;
    connection_limits::Behaviour::new(
        ConnectionLimits::default()
            .with_max_established(Some(max))
            .with_max_established_incoming(Some(max_incoming))
            .with_max_pending_incoming(Some(max_incoming))
            .with_max_established_per_peer(Some(MAX_CONNECTIONS_PER_PEER)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::{
        core::{ConnectedPoint, Endpoint, transport::PortUse},
        swarm::{ConnectionId, FromSwarm, NetworkBehaviour, behaviour::ConnectionEstablished},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Open a connection the way the swarm does, returning whether it is allowed
    fn connect(limits: &mut connection_limits::Behaviour, peer: PeerId, incoming: bool) -> bool {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let connection_id = ConnectionId::new_unchecked(NEXT_ID.fetch_add(1, Ordering::Relaxed));
        let addr = Multiaddr::empty();
        let (role, port_use) = (Endpoint::Dialer, PortUse::New);
        let (allowed, endpoint) = if incoming {
            let allowed = limits
                .handle_pending_inbound_connection(connection_id, &addr, &addr)
                .is_ok()
                && limits
                    .handle_established_inbound_connection(connection_id, peer, &addr, &addr)
                    .is_ok();
            let endpoint = ConnectedPoint::Listener {
                local_addr: addr.clone(),
                send_back_addr: addr,
            };
            (allowed, endpoint)
        } else {
            let allowed = limits
                .handle_pending_outbound_connection(connection_id, Some(peer), &[], role)
                .is_ok()
                && limits
                    .handle_established_outbound_connection(
                        connection_id,
                        peer,
                        &addr,
                        role,
                        port_use,
                    )
                    .is_ok();
            let endpoint = ConnectedPoint::Dialer {
                address: addr,
                role_override: role,
                port_use,
            };
            (allowed, endpoint)
        };
        if allowed {
            limits.on_swarm_event(FromSwarm::ConnectionEstablished(ConnectionEstablished {
                peer_id: peer,
                connection_id,
                endpoint: &endpoint,
                failed_addresses: &[],
                other_established: 0,
            }));
        }
        allowed
    }

    #[test]
    fn incoming_connections_cannot_take_every_slot() {
        let mut limits = limit_connections(8);
        let mut open = |incoming| {
            (0..10)
                .filter(|_| connect(&mut limits, PeerId::random(), incoming))
                .count()
        };
        assert_eq!(open(true), 6);
        assert_eq!(open(false), 2);
    }

    #[test]
    fn connections_per_peer_are_limited() {
        let mut limits = limit_connections(8);
        let peer = PeerId::random();
        for incoming in [true, false, true, false] {
            assert!(connect(&mut limits, peer, incoming));
        }
        assert!(!connect(&mut limits, peer, true));
        assert!(!connect(&mut limits, peer, false));
        assert!(connect(&mut limits, PeerId::random(), true));
    }

    #[test]
    fn local_peers_use_up_connections_but_are_never_refused() {
        let local = PeerId::random();
        for incoming in [true, false] {
            // With the only slot taken by another peer
            let mut limits = limit_connections(1);
            limits.bypass_peer_id(&local);
            assert!(connect(&mut limits, PeerId::random(), incoming));
            assert!(connect(&mut limits, local, incoming));

            // With the only slot taken by the local peer
            let mut limits = limit_connections(1);
            limits.bypass_peer_id(&local);
            assert!(connect(&mut limits, local, incoming));
            assert!(!connect(&mut limits, PeerId::random(), incoming));

            limits.remove_peer_id(&local);
            assert!(!connect(&mut limits, local, incoming));
        }
    }
}
