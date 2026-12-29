//! The task that owns the swarm. Everything else sends it commands.

use super::addresses::{peer_id_of, update_addresses};
use super::behaviour::{
    CipherStreamBehaviour, CipherStreamBehaviourEvent, Kademlia, PROTOCOL_VERSION,
};
use super::{IncomingRequest, NetworkEvent, PeerStatus, RequestError};
use crate::core::{
    domain::{DomainEvent, Peer},
    traits::{DomainResult, EventPublisher},
};
use crate::infrastructure::data_dir::DataDir;
use crate::protocol::{DataReply, DataRequest, Offer, OfferReply};
use futures::stream::StreamExt;
use libp2p::{
    Multiaddr, PeerId, Swarm, TransportError, gossipsub, identify, kad, mdns,
    multiaddr::Protocol,
    ping,
    request_response::{self, OutboundFailure, OutboundRequestId, ResponseChannel},
    swarm::{
        ConnectionId, SwarmEvent,
        dial_opts::{DialOpts, PeerCondition},
    },
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::SystemTime;
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing::{debug, error, info, warn};

const DHT_DISABLED: &str = "The DHT is off because no bootstrap peers are configured";

pub(super) type Outcome<T> = oneshot::Sender<Result<T, RequestError>>;

/// Where the outcome of a command goes. The caller may have stopped waiting, in
/// which case nobody needs it.
pub(super) type Reply<T> = oneshot::Sender<DomainResult<T>>;

/// Commands for the task that owns the swarm
#[derive(Debug)]
pub(super) enum NetworkCommand {
    Listen(u16, Reply<()>),
    /// Answered once the connection is open, or could not be opened
    Connect(Multiaddr, Reply<PeerId>),
    ListPeers(Reply<Vec<PeerStatus>>),
    ListAddresses(Reply<Vec<Multiaddr>>),
    Offer(PeerId, Offer, Outcome<OfferReply>),
    ReplyToOffer(ResponseChannel<OfferReply>, OfferReply),
    RequestData(PeerId, DataRequest, Outcome<DataReply>),
    ReplyWithData(ResponseChannel<DataReply>, DataReply),
    SubscribeTopic(String, Reply<()>),
    PublishMessage {
        topic: String,
        data: Vec<u8>,
        reply: Reply<()>,
    },
    // Advanced peer discovery commands
    BootstrapKademlia(Vec<Multiaddr>, Reply<()>),
    FindClosestPeers(PeerId, Reply<()>),
    AddKademliaAddress(PeerId, Multiaddr, Reply<()>),
}

/// Owns the swarm and handles all of its commands and events
pub(super) struct SwarmTask {
    swarm: Swarm<CipherStreamBehaviour>,
    event_tx: broadcast::Sender<NetworkEvent>,
    domain_event_tx: mpsc::Sender<DomainEvent>,
    request_tx: mpsc::Sender<IncomingRequest>,
    /// Callers waiting for an answer from another peer
    offers: HashMap<OutboundRequestId, Outcome<OfferReply>>,
    data_requests: HashMap<OutboundRequestId, Outcome<DataReply>>,
    /// Whether joining the DHT has been started, or is not wanted
    bootstrapped: bool,
    /// The open connections, with the address if it was us who connected
    connections: HashMap<ConnectionId, (PeerId, Option<Multiaddr>)>,
    /// Peers that currently announce themselves on the local network
    local_peers: HashMap<PeerId, Vec<Multiaddr>>,
    /// Connected peers that run CipherStream
    cipherstream_peers: HashSet<PeerId>,
    /// Callers waiting for a connection they asked for
    dials: HashMap<ConnectionId, Reply<PeerId>>,
    /// Callers waiting for the DHT to find the peer they want to connect to
    lookups: HashMap<kad::QueryId, (PeerId, Reply<PeerId>)>,
    /// Keeps other nodes from using our identity until the swarm is gone. Hence
    /// this comes after it, as fields are dropped in order.
    _data_dir: Option<Arc<DataDir>>,
}

impl SwarmTask {
    pub(super) fn new(
        swarm: Swarm<CipherStreamBehaviour>,
        event_tx: broadcast::Sender<NetworkEvent>,
        domain_event_tx: mpsc::Sender<DomainEvent>,
        request_tx: mpsc::Sender<IncomingRequest>,
        data_dir: Option<Arc<DataDir>>,
    ) -> Self {
        Self {
            bootstrapped: !swarm.behaviour().kademlia.is_enabled(),
            swarm,
            event_tx,
            domain_event_tx,
            request_tx,
            offers: HashMap::new(),
            data_requests: HashMap::new(),
            connections: HashMap::new(),
            local_peers: HashMap::new(),
            cipherstream_peers: HashSet::new(),
            dials: HashMap::new(),
            lookups: HashMap::new(),
            _data_dir: data_dir,
        }
    }

    pub(super) async fn run(mut self, mut command_rx: mpsc::UnboundedReceiver<NetworkCommand>) {
        loop {
            tokio::select! {
                command = command_rx.recv() => {
                    // The service was dropped, so nobody can use this swarm any more
                    let Some(command) = command else { break };
                    self.handle_command(command);
                }
                event = self.swarm.select_next_some() => self.handle_swarm_event(event),
            }
        }
    }

    /// Handle commands sent to the swarm
    fn handle_command(&mut self, command: NetworkCommand) {
        match command {
            NetworkCommand::Listen(port, reply) => {
                let _ = reply.send(self.listen(port));
            }
            NetworkCommand::Connect(addr, reply) => self.connect(addr, reply),
            NetworkCommand::ListPeers(reply) => {
                let _ = reply.send(Ok(self.list_peers()));
            }
            NetworkCommand::ListAddresses(reply) => {
                let _ = reply.send(Ok(self.swarm.listeners().cloned().collect()));
            }
            NetworkCommand::Offer(peer_id, offer, outcome) => {
                let offers = &mut self.swarm.behaviour_mut().offers;
                let id = offers.send_request(&peer_id, offer);
                self.offers.insert(id, outcome);
            }
            NetworkCommand::RequestData(peer_id, request, outcome) => {
                let data = &mut self.swarm.behaviour_mut().data;
                let id = data.send_request(&peer_id, request);
                self.data_requests.insert(id, outcome);
            }
            // These fail if the peer went away before it was answered
            NetworkCommand::ReplyToOffer(channel, reply) => {
                let offers = &mut self.swarm.behaviour_mut().offers;
                let _ = offers.send_response(channel, reply);
            }
            NetworkCommand::ReplyWithData(channel, reply) => {
                let data = &mut self.swarm.behaviour_mut().data;
                let _ = data.send_response(channel, reply);
            }
            NetworkCommand::SubscribeTopic(topic, reply) => {
                let _ = reply.send(self.subscribe(topic));
            }
            NetworkCommand::PublishMessage { topic, data, reply } => {
                let _ = reply.send(self.publish_gossip(topic, data));
            }
            NetworkCommand::BootstrapKademlia(peers, reply) => {
                let _ = reply.send(self.bootstrap_kademlia(peers));
            }
            NetworkCommand::FindClosestPeers(peer_id, reply) => {
                let _ = reply.send(self.kademlia().map(|kademlia| {
                    kademlia.get_closest_peers(peer_id);
                    debug!("Kademlia finding closest peers to {}", peer_id);
                }));
            }
            NetworkCommand::AddKademliaAddress(peer_id, addr, reply) => {
                let _ = reply.send(self.kademlia().map(|kademlia| {
                    info!("Kademlia adding address {} for peer {}", addr, peer_id);
                    kademlia.add_address(&peer_id, addr);
                }));
            }
        }
    }

    fn kademlia(&mut self) -> DomainResult<&mut Kademlia> {
        let kademlia = self.swarm.behaviour_mut().kademlia.as_mut();
        Ok(kademlia.ok_or(DHT_DISABLED)?)
    }

    fn subscribe(&mut self, topic: String) -> DomainResult<()> {
        let topic = gossipsub::IdentTopic::new(topic);
        let gossipsub = &mut self.swarm.behaviour_mut().gossipsub;
        gossipsub
            .subscribe(&topic)
            .map_err(|e| format!("Failed to subscribe to topic: {}", e))?;
        info!("Subscribed to topic: {}", topic);
        Ok(())
    }

    fn publish_gossip(&mut self, topic: String, data: Vec<u8>) -> DomainResult<()> {
        let topic = gossipsub::IdentTopic::new(topic);
        let gossipsub = &mut self.swarm.behaviour_mut().gossipsub;
        gossipsub
            .publish(topic.clone(), data)
            .map_err(|e| match e {
                gossipsub::PublishError::NoPeersSubscribedToTopic => {
                    format!("No connected peer has subscribed to {topic}")
                }
                e => format!("Failed to publish message: {e}"),
            })?;
        info!("Published message to topic: {}", topic);
        Ok(())
    }

    fn bootstrap_kademlia(&mut self, peers: Vec<Multiaddr>) -> DomainResult<()> {
        let kademlia = self.kademlia()?;
        // Bootstrapping queries the routing table, so fill that first
        for addr in peers {
            if let Some(peer_id) = peer_id_of(&addr) {
                kademlia.add_address(&peer_id, addr);
            } else {
                warn!("Ignoring bootstrap peer without a peer ID: {addr}");
            }
        }
        kademlia
            .bootstrap()
            .map_err(|e| format!("Kademlia bootstrap failed: {}", e))?;
        info!("Kademlia bootstrap started");
        Ok(())
    }

    /// Connect to the peer at `addr`, or if that is only a peer ID, to wherever
    /// the peer can be found
    fn connect(&mut self, addr: Multiaddr, reply: Reply<PeerId>) {
        let Some(peer_id) = peer_id_of(&addr) else {
            let connected = self.connections.values().find(|(peer_id, dialed)| {
                let addr = addr.clone().with(Protocol::P2p(*peer_id));
                dialed.as_ref() == Some(&addr)
            });
            if let Some((peer_id, _)) = connected {
                let _ = reply.send(Ok(*peer_id));
                return;
            }
            let dial = DialOpts::unknown_peer_id().address(addr);
            return self.dial(dial.allocate_new_port().build(), reply);
        };

        if peer_id == *self.swarm.local_peer_id() {
            let _ = reply.send(Err("This is the peer ID of this node itself".into()));
        } else if self.swarm.is_connected(&peer_id) {
            let _ = reply.send(Ok(peer_id));
        } else if addr.iter().count() > 1 {
            self.dial_peer(peer_id, vec![addr], reply);
        } else if let Some(addresses) = self.local_peers.get(&peer_id) {
            self.dial_peer(peer_id, addresses.clone(), reply);
        } else if let Ok(kademlia) = self.kademlia() {
            info!("Looking up the address of {}", peer_id);
            let query = kademlia.get_closest_peers(peer_id);
            self.lookups.insert(query, (peer_id, reply));
        } else {
            let error = format!("{peer_id} is not on the local network, so its address is needed");
            let _ = reply.send(Err(error.into()));
        }
    }

    fn dial_peer(&mut self, peer_id: PeerId, addresses: Vec<Multiaddr>, reply: Reply<PeerId>) {
        let dial = DialOpts::peer_id(peer_id)
            // An attempt already in progress could be to addresses that do not work
            .condition(PeerCondition::Always)
            .addresses(addresses)
            // See `handle_mdns_event`
            .allocate_new_port();
        self.dial(dial.build(), reply);
    }

    /// Dial, and answer once the outcome is known
    fn dial(&mut self, dial: DialOpts, reply: Reply<PeerId>) {
        let connection_id = dial.connection_id();
        match self.swarm.dial(dial) {
            Ok(()) => {
                self.dials.insert(connection_id, reply);
            }
            Err(e) => {
                let _ = reply.send(Err(format!("Failed to connect: {e}").into()));
            }
        }
    }

    /// Continue connecting to a peer whose address was looked up in the DHT
    fn finish_lookup(&mut self, query: kad::QueryId, found: &[kad::PeerInfo]) {
        let Some((peer_id, reply)) = self.lookups.remove(&query) else {
            return;
        };
        if self.swarm.is_connected(&peer_id) {
            // Queries talk to the peers that they find
            let _ = reply.send(Ok(peer_id));
        } else if let Some(peer) = found.iter().find(|p| p.peer_id == peer_id) {
            self.dial_peer(peer_id, peer.addrs.clone(), reply);
        } else {
            let _ = reply.send(Err(format!("Could not find an address of {peer_id}").into()));
        }
    }

    fn list_peers(&self) -> Vec<PeerStatus> {
        let mut peers: HashMap<PeerId, Vec<&Multiaddr>> = HashMap::new();
        // Addresses that worked come first
        for (peer_id, addr) in self.connections.values() {
            peers.entry(*peer_id).or_default().extend(addr);
        }
        for (peer_id, addresses) in &self.local_peers {
            let known = peers.entry(*peer_id).or_default();
            for addr in addresses {
                if !known.contains(&addr) {
                    known.push(addr);
                }
            }
        }
        let mut peers: Vec<PeerStatus> = peers
            .into_iter()
            .map(|(peer_id, addresses)| PeerStatus {
                id: peer_id.to_string(),
                addresses: addresses.iter().map(ToString::to_string).collect(),
                connected: self.swarm.is_connected(&peer_id),
                local: self.local_peers.contains_key(&peer_id),
                cipherstream: self.cipherstream_peers.contains(&peer_id),
            })
            .collect();
        peers.sort_by(|a, b| a.id.cmp(&b.id));
        peers
    }

    fn listen(&mut self, port: u16) -> DomainResult<()> {
        // libp2p shares its port with any other libp2p node of the same user, so
        // two nodes would each get some of the connections. A plain socket does
        // not share, and fails if the port is taken.
        std::net::TcpListener::bind((std::net::Ipv4Addr::UNSPECIFIED, port))
            .map_err(|e| format!("Failed to listen on port {port}: {e}"))?;

        let addr = Multiaddr::from(std::net::Ipv4Addr::UNSPECIFIED).with(Protocol::Tcp(port));
        self.swarm.listen_on(addr).map_err(|e| match e {
            // `TransportError` itself does not display the underlying cause
            TransportError::Other(e) => format!("Failed to listen on port {port}: {e}"),
            e => format!("Failed to listen on port {port}: {e}"),
        })?;
        Ok(())
    }

    /// Handle individual swarm events
    fn handle_swarm_event(&mut self, event: SwarmEvent<CipherStreamBehaviourEvent>) {
        match event {
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("Listening on {}", address);
                if !self.bootstrapped
                    && let Some(kademlia) = self.swarm.behaviour_mut().kademlia.as_mut()
                {
                    match kademlia.bootstrap() {
                        Ok(_) => {
                            info!("Kademlia bootstrap initiated successfully");
                            self.bootstrapped = true;
                        }
                        Err(e) => warn!("Kademlia bootstrap failed: {}", e),
                    }
                }
            }
            // A peer can have several connections; only the first and last one
            // change whether we are connected to it.
            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                num_established,
                ..
            } => {
                let addr = endpoint.is_dialer().then(|| {
                    // The peer ID is missing if we did not know who would answer
                    let addr = endpoint.get_remote_address().clone();
                    addr.with_p2p(peer_id).unwrap_or_else(|addr| addr)
                });
                self.connections.insert(connection_id, (peer_id, addr));
                if let Some(reply) = self.dials.remove(&connection_id) {
                    let _ = reply.send(Ok(peer_id));
                }
                if num_established.get() == 1 {
                    info!("Connected to peer: {}", peer_id);
                    self.emit(NetworkEvent::PeerConnected(peer_id));
                    self.publish(DomainEvent::PeerConnected {
                        peer_id: peer_id.into(),
                    });
                }
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                connection_id,
                num_established,
                ..
            } => {
                self.connections.remove(&connection_id);
                if num_established == 0 {
                    info!("Disconnected from peer: {}", peer_id);
                    self.cipherstream_peers.remove(&peer_id);
                    self.emit(NetworkEvent::PeerDisconnected(peer_id));
                    self.publish(DomainEvent::PeerDisconnected {
                        peer_id: peer_id.into(),
                    });
                }
            }
            SwarmEvent::OutgoingConnectionError {
                connection_id,
                peer_id,
                error,
            } => {
                // Routine on a public DHT, where many advertised peers are gone
                let peer = peer_id.map_or("unknown peer".to_string(), |id| id.to_string());
                debug!("Failed to connect to {peer}: {error}");
                if let Some(reply) = self.dials.remove(&connection_id) {
                    let _ = reply.send(match peer_id {
                        // Another attempt succeeded in the meantime
                        Some(peer_id) if self.swarm.is_connected(&peer_id) => Ok(peer_id),
                        _ => Err(format!("Failed to connect: {error}").into()),
                    });
                }
            }
            SwarmEvent::Behaviour(event) => match event {
                CipherStreamBehaviourEvent::Offers(event) => {
                    handle_request_event(
                        event,
                        &mut self.offers,
                        &self.request_tx,
                        IncomingRequest::Offer,
                    );
                }
                CipherStreamBehaviourEvent::Data(event) => {
                    handle_request_event(
                        event,
                        &mut self.data_requests,
                        &self.request_tx,
                        IncomingRequest::Data,
                    );
                }
                CipherStreamBehaviourEvent::Ping(event) => self.handle_ping_event(event),
                CipherStreamBehaviourEvent::Gossipsub(event) => self.handle_gossipsub_event(event),
                CipherStreamBehaviourEvent::Identify(event) => self.handle_identify_event(event),
                CipherStreamBehaviourEvent::Mdns(event) => self.handle_mdns_event(event),
                CipherStreamBehaviourEvent::Kademlia(event) => self.handle_kademlia_event(event),
            },
            _ => {}
        }
    }

    /// Handle ping events by closing connections that no longer work. Otherwise
    /// requests on them would wait for an answer that never comes.
    fn handle_ping_event(&mut self, event: ping::Event) {
        match event.result {
            Ok(_) | Err(ping::Failure::Unsupported) => {}
            Err(e) => {
                debug!("Closing connection to {}: {}", event.peer, e);
                self.swarm.close_connection(event.connection);
            }
        }
    }

    /// Handle gossipsub events (peer discovery and messaging)
    fn handle_gossipsub_event(&self, event: gossipsub::Event) {
        match event {
            gossipsub::Event::Message {
                propagation_source,
                message,
                ..
            } => self.emit(NetworkEvent::GossipMessage {
                // The author, who may not be the neighbour that relayed it to us
                from: message.source.unwrap_or(propagation_source),
                topic: message.topic.into_string(),
                data: message.data,
            }),
            gossipsub::Event::Subscribed { peer_id, topic } => {
                debug!("Peer {} subscribed to topic: {}", peer_id, topic);
            }
            gossipsub::Event::Unsubscribed { peer_id, topic } => {
                debug!("Peer {} unsubscribed from topic: {}", peer_id, topic);
            }
            _ => {}
        }
    }

    /// Handle identify events
    fn handle_identify_event(&mut self, event: identify::Event) {
        match event {
            identify::Event::Received { peer_id, info, .. } => {
                debug!("Identified peer {}: {}", peer_id, info.protocol_version);
                // The connection may be gone again by now
                if info.protocol_version == PROTOCOL_VERSION && self.swarm.is_connected(&peer_id) {
                    self.cipherstream_peers.insert(peer_id);
                }
                // Kademlia does not learn listen addresses of its peers by itself
                if info.protocols.contains(&kad::PROTOCOL_NAME)
                    && let Some(kademlia) = self.swarm.behaviour_mut().kademlia.as_mut()
                {
                    update_addresses(kademlia, peer_id, info.listen_addrs);
                }
            }
            identify::Event::Sent { peer_id, .. } => {
                debug!("Sent identify info to {}", peer_id);
            }
            _ => {}
        }
    }

    /// Handle mDNS events by connecting to the peers found on the local network
    fn handle_mdns_event(&mut self, event: mdns::Event) {
        match event {
            mdns::Event::Discovered(list) => {
                let mut discovered: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
                for (peer_id, addr) in list {
                    discovered.entry(peer_id).or_default().push(addr);
                }
                for (peer_id, addresses) in discovered {
                    info!("mDNS discovered peer: {}", peer_id);
                    self.announce_discovered(peer_id, &addresses);

                    // DHT traffic must not use up the connections to local peers
                    self.swarm.behaviour_mut().limits.bypass_peer_id(&peer_id);

                    let known = self.local_peers.entry(peer_id).or_default();
                    known.extend(addresses.iter().cloned());

                    // The peer discovers us at the same moment and dials back. If
                    // both dialed from their listening port, TCP would merge the
                    // attempts into one connection with two initiators, and the
                    // handshake would fail. Hence the new port.
                    let dial = DialOpts::peer_id(peer_id)
                        .addresses(addresses)
                        .allocate_new_port()
                        .build();
                    // Fails harmlessly if we are already connected or dialing
                    if let Err(e) = self.swarm.dial(dial) {
                        debug!("Not dialing {}: {}", peer_id, e);
                    }
                }
            }
            // Only the advertisement expired. An open connection stays usable,
            // and its end is reported by `ConnectionClosed`.
            mdns::Event::Expired(list) => {
                for (peer_id, addr) in list {
                    debug!("mDNS record expired: {} at {}", peer_id, addr);
                    if let Some(known) = self.local_peers.get_mut(&peer_id) {
                        known.retain(|a| *a != addr);
                        // It may still be known under another address
                        if known.is_empty() {
                            self.local_peers.remove(&peer_id);
                            self.swarm.behaviour_mut().limits.remove_peer_id(&peer_id);
                        }
                    }
                }
            }
        }
    }

    /// Handle Kademlia events
    fn handle_kademlia_event(&mut self, event: kad::Event) {
        match event {
            kad::Event::OutboundQueryProgressed { id, result, .. } => match result {
                kad::QueryResult::GetClosestPeers(result) => {
                    // A query that runs out of time still reports what it found
                    let peers = match result {
                        Ok(kad::GetClosestPeersOk { peers, .. }) => peers,
                        Err(kad::GetClosestPeersError::Timeout { peers, .. }) => peers,
                    };
                    debug!("Kademlia found {} close peers", peers.len());
                    for peer in &peers {
                        self.announce_discovered(peer.peer_id, &peer.addrs);
                    }
                    self.finish_lookup(id, &peers);
                }
                kad::QueryResult::Bootstrap(Ok(kad::BootstrapOk { num_remaining, .. })) => {
                    if num_remaining == 0 {
                        // Kademlia reports success even if every peer was unreachable
                        let connected = self.swarm.connected_peers().count();
                        if connected == 0 {
                            warn!("Kademlia bootstrap ended without reaching any peer");
                        } else {
                            info!("Kademlia bootstrap complete, connected to {connected} peers");
                        }
                    } else {
                        debug!(
                            "Kademlia bootstrap in progress... {} queries remaining",
                            num_remaining
                        );
                    }
                }
                kad::QueryResult::Bootstrap(Err(e)) => {
                    warn!("Kademlia bootstrap failed: {}", e);
                }
                _ => {} // Handle other query results as needed
            },
            kad::Event::RoutingUpdated {
                peer,
                is_new_peer: true,
                addresses,
                ..
            } => {
                debug!("Kademlia added peer to routing table: {}", peer);
                self.announce_discovered(peer, &addresses.into_vec());
            }
            kad::Event::InboundRequest {
                request:
                    kad::InboundRequest::FindNode {
                        num_closer_peers, ..
                    },
            } => {
                debug!(
                    "Kademlia received FindNode request, returning {} peers",
                    num_closer_peers
                );
            }
            _ => {} // Handle other Kademlia events as needed
        }
    }

    fn announce_discovered(&self, peer_id: PeerId, addresses: &[Multiaddr]) {
        self.emit(NetworkEvent::PeerDiscovered(peer_id));
        self.publish(DomainEvent::PeerDiscovered {
            peer: Peer {
                id: peer_id.into(),
                addresses: addresses.iter().map(ToString::to_string).collect(),
                last_seen: SystemTime::now(),
                is_connected: self.swarm.is_connected(&peer_id),
            },
        });
    }

    fn emit(&self, event: NetworkEvent) {
        // Only fails when the service, and with it the receiver, is gone
        let _ = self.event_tx.send(event);
    }

    fn publish(&self, event: DomainEvent) {
        // Waiting for room would stop the network until the handlers catch up
        if let Err(e) = self.domain_event_tx.try_send(event) {
            warn!("Dropped a domain event: {}", e);
        }
    }
}

/// Publish domain events in order, until the swarm task is gone.
///
/// This is a task of its own because event handlers may call the network
/// service, which would never return if the swarm task was waiting for them.
pub(super) async fn publish_domain_events(
    mut events: mpsc::Receiver<DomainEvent>,
    publisher: Arc<dyn EventPublisher>,
) {
    while let Some(event) = events.recv().await {
        if let Err(e) = publisher.publish(event).await {
            error!("Failed to publish domain event: {}", e);
        }
    }
}

/// Pass on requests to whoever handles them, and answers to whoever waits for them
fn handle_request_event<Request, Response>(
    event: request_response::Event<Request, Response>,
    waiting: &mut HashMap<OutboundRequestId, Outcome<Response>>,
    request_tx: &mpsc::Sender<IncomingRequest>,
    incoming: fn(PeerId, Request, ResponseChannel<Response>) -> IncomingRequest,
) {
    use request_response::{Event, Message};
    match event {
        Event::Message { peer, message, .. } => match message {
            Message::Request {
                request, channel, ..
            } => {
                if request_tx
                    .try_send(incoming(peer, request, channel))
                    .is_err()
                {
                    debug!("Dropped a request from {}", peer);
                }
            }
            Message::Response {
                request_id,
                response,
            } => {
                if let Some(outcome) = waiting.remove(&request_id) {
                    let _ = outcome.send(Ok(response));
                }
            }
        },
        Event::OutboundFailure {
            peer,
            request_id,
            error,
            ..
        } => {
            debug!("Request to {} failed: {}", peer, error);
            if let Some(outcome) = waiting.remove(&request_id) {
                let _ = outcome.send(Err(match error {
                    OutboundFailure::UnsupportedProtocols => RequestError::Unsupported,
                    e => RequestError::Lost(e.to_string()),
                }));
            }
        }
        Event::InboundFailure { peer, error, .. } => {
            debug!("Request from {} failed: {}", peer, error);
        }
        Event::ResponseSent { .. } => {}
    }
}
