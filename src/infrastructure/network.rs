use crate::core::{
    domain::{DomainEvent, Peer},
    traits::{DomainResult, EventPublisher, NetworkService},
};
use crate::file_transfer::{
    FileTransferCodec, FileTransferProtocol, ProtocolRequest, ProtocolResponse,
};
use crate::infrastructure::config::AppConfig;
use async_trait::async_trait;
use futures::stream::StreamExt;
use libp2p::{
    Multiaddr, PeerId, Swarm, SwarmBuilder, TransportError,
    connection_limits::{self, ConnectionLimits},
    gossipsub, identify, identity, kad, mdns,
    multiaddr::Protocol,
    noise, request_response,
    swarm::{NetworkBehaviour, SwarmEvent, behaviour::toggle::Toggle, dial_opts::DialOpts},
    tcp, yamux,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, SystemTime};
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tracing::{debug, error, info, warn};

pub use behaviour::{CipherStreamBehaviour, CipherStreamBehaviourEvent};

// The derive generates code that recent compilers report as unreachable. A lint
// attribute on the struct does not reach that code, but one on a module does.
#[allow(unreachable_code)]
mod behaviour {
    use super::*;

    /// Network behavior combining all libp2p protocols including advanced features
    #[derive(NetworkBehaviour)]
    pub struct CipherStreamBehaviour {
        // First, so that the others never hear of a connection this one denies
        pub limits: connection_limits::Behaviour,
        pub gossipsub: gossipsub::Behaviour,
        pub identify: identify::Behaviour,
        pub request_response: request_response::Behaviour<FileTransferCodec>,
        pub mdns: mdns::tokio::Behaviour,
        /// Off when no bootstrap peers are configured
        pub kademlia: Toggle<Kademlia>,
    }
}

type Kademlia = kad::Behaviour<kad::store::MemoryStore>;

/// How many unread events are kept. Beyond that, network events push out the
/// oldest one, and domain events are dropped.
const EVENT_BUFFER: usize = 1024;

/// Two peers that dial each other at the same time end up with two connections
const MAX_CONNECTIONS_PER_PEER: u32 = 2;

/// File transfer requests in progress per connection. Each one can hold a file
/// chunk of 2 MiB in memory.
const MAX_STREAMS_PER_CONNECTION: usize = 4;

/// Addresses kept per peer in the Kademlia routing table
const MAX_ADDRESSES_PER_PEER: usize = 8;

const DHT_DISABLED: &str = "The DHT is off because no bootstrap peers are configured";

/// Network events internal to the service
#[derive(Debug, Clone)]
pub enum NetworkEvent {
    /// A peer was found, but there is not necessarily a connection to it
    PeerDiscovered(PeerId),
    PeerConnected(PeerId),
    PeerDisconnected(PeerId),
    FileTransferRequest {
        from: PeerId,
        request: ProtocolRequest,
    },
    FileTransferResponse {
        from: PeerId,
        response: ProtocolResponse,
    },
    GossipMessage {
        from: PeerId,
        topic: String,
        data: Vec<u8>,
    },
}

/// Commands that can be sent to the network service
#[derive(Debug)]
pub enum NetworkCommand {
    StartListening {
        port: u16,
        /// Reports whether the port could be bound
        result: oneshot::Sender<DomainResult<()>>,
    },
    ConnectToPeer(Multiaddr),
    SendFileRequest {
        peer_id: PeerId,
        request: ProtocolRequest,
    },
    SubscribeTopic(String),
    PublishMessage {
        topic: String,
        data: Vec<u8>,
    },
    // Advanced peer discovery commands
    BootstrapKademlia(Vec<Multiaddr>),
    FindClosestPeers(PeerId),
    AddKademliaAddress {
        peer_id: PeerId,
        addr: Multiaddr,
    },
}

/// Peers with at least one open connection, shared with the swarm task
type ConnectedPeers = Arc<RwLock<HashSet<PeerId>>>;

/// Network service implementation using libp2p.
///
/// The swarm runs on its own task, which stops when this service is dropped.
pub struct LibP2pNetworkService {
    command_tx: mpsc::UnboundedSender<NetworkCommand>,
    event_rx: Mutex<broadcast::Receiver<NetworkEvent>>,
    connected_peers: ConnectedPeers,
    local_peer_id: PeerId,
    dht_enabled: bool,
}

impl LibP2pNetworkService {
    /// Create a new libp2p network service
    pub async fn new(
        config: Arc<AppConfig>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> DomainResult<Self> {
        // The identity is not persisted: every run gets a new peer ID
        let local_key = identity::Keypair::generate_ed25519();
        let local_peer_id = PeerId::from(local_key.public());

        info!("Local peer id: {}", local_peer_id);

        // Configure gossipsub
        let gossipsub_config = gossipsub::ConfigBuilder::default()
            .heartbeat_interval(Duration::from_secs(10))
            .validation_mode(gossipsub::ValidationMode::Strict)
            .build()
            .map_err(|e| format!("Failed to build gossipsub config: {}", e))?;

        let gossipsub = gossipsub::Behaviour::new(
            gossipsub::MessageAuthenticity::Signed(local_key.clone()),
            gossipsub_config,
        )
        .map_err(|e| format!("Failed to create gossipsub: {}", e))?;

        // Configure identify
        let identify = identify::Behaviour::new(identify::Config::new(
            "/cipherstream/1.0.0".to_string(),
            local_key.public(),
        ));

        // Configure request-response for file transfers
        let protocols = [(
            FileTransferProtocol::new(),
            request_response::ProtocolSupport::Full,
        )];
        let request_response = request_response::Behaviour::with_codec(
            FileTransferCodec,
            protocols,
            request_response::Config::default()
                .with_max_concurrent_streams(MAX_STREAMS_PER_CONNECTION),
        );

        // Configure mDNS for local peer discovery
        let mdns = mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer_id)
            .map_err(|e| format!("Failed to create mDNS: {}", e))?;

        // Configure Kademlia DHT for global peer routing. Without bootstrap peers
        // it has to be off: a local peer could still link us to the global DHT.
        let dht_enabled = !config.network.bootstrap_peers.is_empty();
        let kademlia = dht_enabled.then(|| {
            let mut kademlia =
                Kademlia::new(local_peer_id, kad::store::MemoryStore::new(local_peer_id));

            // Set Kademlia to server mode to respond to DHT queries
            kademlia.set_mode(Some(kad::Mode::Server));

            for addr in &config.network.bootstrap_peers {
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
        });

        // Create behaviour
        let behaviour = CipherStreamBehaviour {
            limits: limit_connections(config.network.max_connections),
            gossipsub,
            identify,
            request_response,
            mdns,
            kademlia: kademlia.into(),
        };

        // Build swarm
        let swarm = SwarmBuilder::with_existing_identity(local_key)
            .with_tokio()
            .with_tcp(
                tcp::Config::default(),
                noise::Config::new,
                yamux::Config::default,
            )
            .map_err(|e| format!("Failed to build transport: {}", e))?
            // Needed to dial /dnsaddr and /dns addresses such as the bootstrap peers
            .with_dns()
            .map_err(|e| format!("Failed to set up DNS: {}", e))?
            .with_behaviour(|_| Ok(behaviour))
            .map_err(|e| format!("Failed to build behaviour: {}", e))?
            .with_swarm_config(|c| c.with_idle_connection_timeout(Duration::from_secs(30)))
            .build();

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = broadcast::channel(EVENT_BUFFER);
        let (domain_event_tx, domain_event_rx) = mpsc::channel(EVENT_BUFFER);
        let connected_peers = ConnectedPeers::default();

        let task = SwarmTask {
            swarm,
            event_tx,
            domain_event_tx,
            connected_peers: connected_peers.clone(),
            bootstrapped: !dht_enabled,
        };
        tokio::spawn(task.run(command_rx));
        tokio::spawn(publish_domain_events(domain_event_rx, event_publisher));

        Ok(Self {
            command_tx,
            event_rx: Mutex::new(event_rx),
            connected_peers,
            local_peer_id,
            dht_enabled,
        })
    }

    /// Start listening on `port` (0 picks a free one), returning once it is bound
    pub async fn start(&self, port: u16) -> DomainResult<()> {
        let (result, bound) = oneshot::channel();
        self.command_tx
            .send(NetworkCommand::StartListening { port, result })
            .map_err(|e| format!("Failed to send start command: {}", e))?;
        bound.await.map_err(|_| "Network task stopped")?
    }

    /// Connect to a specific peer
    pub async fn connect_to_peer(&self, addr: Multiaddr) -> DomainResult<()> {
        self.command_tx
            .send(NetworkCommand::ConnectToPeer(addr))
            .map_err(|e| format!("Failed to send connect command: {}", e))?;
        Ok(())
    }

    /// Send a file transfer request
    pub async fn send_file_request(
        &self,
        peer_id: PeerId,
        request: ProtocolRequest,
    ) -> DomainResult<()> {
        self.command_tx
            .send(NetworkCommand::SendFileRequest { peer_id, request })
            .map_err(|e| format!("Failed to send file request command: {}", e))?;
        Ok(())
    }

    /// Subscribe to a gossipsub topic
    pub async fn subscribe_topic(&self, topic: &str) -> DomainResult<()> {
        self.command_tx
            .send(NetworkCommand::SubscribeTopic(topic.to_string()))
            .map_err(|e| format!("Failed to send subscribe command: {}", e))?;
        Ok(())
    }

    /// Publish a message to a gossipsub topic
    pub async fn publish_message(&self, topic: &str, data: Vec<u8>) -> DomainResult<()> {
        self.command_tx
            .send(NetworkCommand::PublishMessage {
                topic: topic.to_string(),
                data,
            })
            .map_err(|e| format!("Failed to send publish command: {}", e))?;
        Ok(())
    }

    /// Get the peers we currently have an open connection to
    pub async fn get_connected_peers(&self) -> Vec<PeerId> {
        self.connected_peers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .copied()
            .collect()
    }

    /// Get local peer ID
    pub fn local_peer_id(&self) -> PeerId {
        self.local_peer_id
    }

    // Advanced peer discovery methods. These fail if the DHT is off, see
    // `NetworkConfig::bootstrap_peers`.

    fn require_dht(&self) -> DomainResult<()> {
        if self.dht_enabled {
            Ok(())
        } else {
            Err(DHT_DISABLED.into())
        }
    }

    /// Bootstrap the Kademlia DHT with known peers
    pub async fn bootstrap_kademlia(&self, bootstrap_peers: Vec<Multiaddr>) -> DomainResult<()> {
        self.require_dht()?;
        self.command_tx
            .send(NetworkCommand::BootstrapKademlia(bootstrap_peers))
            .map_err(|e| format!("Failed to send bootstrap command: {}", e))?;
        Ok(())
    }

    /// Find closest peers to a target peer ID using Kademlia
    pub async fn find_closest_peers(&self, target: PeerId) -> DomainResult<()> {
        self.require_dht()?;
        self.command_tx
            .send(NetworkCommand::FindClosestPeers(target))
            .map_err(|e| format!("Failed to send find peers command: {}", e))?;
        Ok(())
    }

    /// Add a peer address to the Kademlia routing table
    pub async fn add_kademlia_address(&self, peer_id: PeerId, addr: Multiaddr) -> DomainResult<()> {
        self.require_dht()?;
        self.command_tx
            .send(NetworkCommand::AddKademliaAddress { peer_id, addr })
            .map_err(|e| format!("Failed to send add address command: {}", e))?;
        Ok(())
    }

    /// Collect network events for a fixed duration and return the most recent ones,
    /// oldest first. This is useful for short-lived discovery flows from the CLI.
    ///
    /// Each event is returned once, so concurrent callers do not see the same ones.
    pub async fn collect_events_for(&self, duration: Duration) -> Vec<NetworkEvent> {
        let mut collected = VecDeque::new();
        let mut dropped = 0;

        // Reaching the deadline is the normal way out, not a failure
        let _ = tokio::time::timeout(duration, async {
            // Another caller can hold this for longer than we are supposed to wait
            let mut events = self.event_rx.lock().await;
            loop {
                match events.recv().await {
                    Ok(event) => {
                        // Peers cause these events, so they must not fill up our memory
                        if collected.len() == EVENT_BUFFER {
                            collected.pop_front();
                            dropped += 1;
                        }
                        collected.push_back(event);
                    }
                    Err(broadcast::error::RecvError::Lagged(missed)) => dropped += missed,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .await;

        if dropped > 0 {
            warn!("Dropped the {dropped} oldest network events");
        }
        collected.into()
    }
}

/// Owns the swarm and handles all of its commands and events
struct SwarmTask {
    swarm: Swarm<CipherStreamBehaviour>,
    event_tx: broadcast::Sender<NetworkEvent>,
    domain_event_tx: mpsc::Sender<DomainEvent>,
    connected_peers: ConnectedPeers,
    /// Whether joining the DHT has been started, or is not wanted
    bootstrapped: bool,
}

impl SwarmTask {
    async fn run(mut self, mut command_rx: mpsc::UnboundedReceiver<NetworkCommand>) {
        loop {
            tokio::select! {
                command = command_rx.recv() => {
                    // The service was dropped, so nobody can use this swarm any more
                    let Some(command) = command else { break };
                    if let Err(e) = self.handle_command(command) {
                        error!("Error handling command: {}", e);
                    }
                }
                event = self.swarm.select_next_some() => self.handle_swarm_event(event),
            }
        }
    }

    /// Handle commands sent to the swarm
    fn handle_command(&mut self, command: NetworkCommand) -> DomainResult<()> {
        let behaviour = self.swarm.behaviour_mut();
        match command {
            NetworkCommand::StartListening { port, result } => {
                // The caller may have stopped waiting, in which case nobody needs the result
                let _ = result.send(self.listen(port));
            }
            NetworkCommand::ConnectToPeer(addr) => {
                self.swarm
                    .dial(addr.clone())
                    .map_err(|e| format!("Failed to dial {}: {}", addr, e))?;
            }
            NetworkCommand::SendFileRequest { peer_id, request } => {
                behaviour.request_response.send_request(&peer_id, request);
                info!("Sent file transfer request to {}", peer_id);
            }
            NetworkCommand::SubscribeTopic(topic) => {
                let topic = gossipsub::IdentTopic::new(topic);
                behaviour
                    .gossipsub
                    .subscribe(&topic)
                    .map_err(|e| format!("Failed to subscribe to topic: {}", e))?;
                info!("Subscribed to topic: {}", topic);
            }
            NetworkCommand::PublishMessage { topic, data } => {
                let topic = gossipsub::IdentTopic::new(topic);
                behaviour
                    .gossipsub
                    .publish(topic.clone(), data)
                    .map_err(|e| format!("Failed to publish message: {}", e))?;
                info!("Published message to topic: {}", topic);
            }
            NetworkCommand::BootstrapKademlia(peers) => {
                let kademlia = behaviour.kademlia.as_mut().ok_or(DHT_DISABLED)?;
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
            }
            NetworkCommand::FindClosestPeers(peer_id) => {
                let kademlia = behaviour.kademlia.as_mut().ok_or(DHT_DISABLED)?;
                kademlia.get_closest_peers(peer_id);
                debug!("Kademlia finding closest peers to {}", peer_id);
            }
            NetworkCommand::AddKademliaAddress { peer_id, addr } => {
                let kademlia = behaviour.kademlia.as_mut().ok_or(DHT_DISABLED)?;
                info!("Kademlia adding address {} for peer {}", addr, peer_id);
                kademlia.add_address(&peer_id, addr);
            }
        }
        Ok(())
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
                num_established,
                ..
            } if num_established.get() == 1 => {
                info!("Connected to peer: {}", peer_id);
                self.connected_peers
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(peer_id);
                self.emit(NetworkEvent::PeerConnected(peer_id));
                self.publish(DomainEvent::PeerConnected {
                    peer_id: peer_id.into(),
                });
            }
            SwarmEvent::ConnectionClosed {
                peer_id,
                num_established: 0,
                ..
            } => {
                info!("Disconnected from peer: {}", peer_id);
                self.connected_peers
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&peer_id);
                self.emit(NetworkEvent::PeerDisconnected(peer_id));
                self.publish(DomainEvent::PeerDisconnected {
                    peer_id: peer_id.into(),
                });
            }
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                // Routine on a public DHT, where many advertised peers are gone
                let peer = peer_id.map_or("unknown peer".to_string(), |id| id.to_string());
                debug!("Failed to connect to {peer}: {error}");
            }
            SwarmEvent::Behaviour(event) => match event {
                CipherStreamBehaviourEvent::RequestResponse(event) => {
                    self.handle_request_response_event(event)
                }
                CipherStreamBehaviourEvent::Gossipsub(event) => self.handle_gossipsub_event(event),
                CipherStreamBehaviourEvent::Identify(event) => self.handle_identify_event(event),
                CipherStreamBehaviourEvent::Mdns(event) => self.handle_mdns_event(event),
                CipherStreamBehaviourEvent::Kademlia(event) => self.handle_kademlia_event(event),
            },
            _ => {}
        }
    }

    /// Handle request-response events (file transfers)
    fn handle_request_response_event(
        &mut self,
        event: request_response::Event<ProtocolRequest, ProtocolResponse>,
    ) {
        match event {
            request_response::Event::Message { peer, message, .. } => match message {
                request_response::Message::Request {
                    request, channel, ..
                } => {
                    info!("Received file transfer request from {}", peer);
                    // Receiving files is not implemented. Say so, rather than
                    // leaving the sender to run into a timeout.
                    let refusal = refuse(&request, "receiving files is not supported yet");
                    if self
                        .swarm
                        .behaviour_mut()
                        .request_response
                        .send_response(channel, refusal)
                        .is_err()
                    {
                        debug!("{} went away before it could be answered", peer);
                    }
                    // No transfer is ever accepted, so chunks are unsolicited.
                    // Buffering them would let a peer fill up our memory.
                    if !matches!(request, ProtocolRequest::FileChunk { .. }) {
                        self.emit(NetworkEvent::FileTransferRequest {
                            from: peer,
                            request,
                        });
                    }
                }
                request_response::Message::Response { response, .. } => {
                    info!("Received file transfer response from {}", peer);
                    self.emit(NetworkEvent::FileTransferResponse {
                        from: peer,
                        response,
                    });
                }
            },
            request_response::Event::OutboundFailure { peer, error, .. } => {
                warn!("Outbound failure to {}: {}", peer, error);
            }
            request_response::Event::InboundFailure { peer, error, .. } => {
                warn!("Inbound failure from {}: {}", peer, error);
            }
            request_response::Event::ResponseSent { .. } => {
                debug!("Response sent");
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
                let behaviour = self.swarm.behaviour_mut();
                for (peer_id, addr) in list {
                    debug!("mDNS record expired: {} at {}", peer_id, addr);
                    // It may still be known under another address
                    if !behaviour.mdns.discovered_nodes().any(|id| *id == peer_id) {
                        behaviour.limits.remove_peer_id(&peer_id);
                    }
                }
            }
        }
    }

    /// Handle Kademlia events
    fn handle_kademlia_event(&mut self, event: kad::Event) {
        match event {
            kad::Event::OutboundQueryProgressed { result, .. } => match result {
                kad::QueryResult::GetClosestPeers(Ok(kad::GetClosestPeersOk { peers, .. })) => {
                    debug!("Kademlia found {} close peers", peers.len());
                    for peer in peers {
                        self.announce_discovered(peer.peer_id, &peer.addrs);
                    }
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
async fn publish_domain_events(
    mut events: mpsc::Receiver<DomainEvent>,
    publisher: Arc<dyn EventPublisher>,
) {
    while let Some(event) = events.recv().await {
        if let Err(e) = publisher.publish(event).await {
            error!("Failed to publish domain event: {}", e);
        }
    }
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

/// Enter the addresses a peer advertises into the routing table, replacing its
/// oldest ones once there are too many.
fn update_addresses(kademlia: &mut Kademlia, peer: PeerId, listen_addrs: Vec<Multiaddr>) {
    let mut advertised: Vec<Multiaddr> = Vec::new();
    for addr in listen_addrs {
        if let Ok(addr) = addr.with_p2p(peer)
            && is_dialable(&addr)
            && !advertised.contains(&addr)
            && advertised.len() < MAX_ADDRESSES_PER_PEER
        {
            advertised.push(addr);
        }
    }
    if advertised.is_empty() {
        return;
    }

    let mut known: Vec<Multiaddr> = Vec::new();
    if let Some(bucket) = kademlia.kbucket(peer) {
        for entry in bucket.iter().filter(|e| *e.node.key.preimage() == peer) {
            known.extend(entry.node.value.iter().cloned());
        }
    }
    if known.is_empty() {
        // The peer may still be waiting for a place in a full bucket. How many
        // addresses it has there is not visible, so start over.
        kademlia.remove_peer(&peer);
    }

    let stale: Vec<_> = known.iter().filter(|a| !advertised.contains(a)).collect();
    let excess = (stale.len() + advertised.len()).saturating_sub(MAX_ADDRESSES_PER_PEER);
    for addr in &advertised {
        kademlia.add_address(&peer, addr.clone());
    }
    for addr in stale.into_iter().take(excess) {
        kademlia.remove_address(&peer, addr);
    }
}

/// Whether our transport can reach this address, which ends in a peer ID, from
/// another machine
fn is_dialable(addr: &Multiaddr) -> bool {
    let mut parts = addr.iter();
    let host = match parts.next() {
        Some(Protocol::Ip4(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
        Some(Protocol::Ip6(ip)) => !ip.is_loopback() && !ip.is_unspecified(),
        Some(Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_)) => true,
        _ => false,
    };
    host && matches!(parts.next(), Some(Protocol::Tcp(_)))
        && matches!(parts.next(), Some(Protocol::P2p(_)))
        && parts.next().is_none()
}

/// The peer ID at the end of an address, if it has one
fn peer_id_of(addr: &Multiaddr) -> Option<PeerId> {
    match addr.iter().last() {
        Some(Protocol::P2p(peer_id)) => Some(peer_id),
        _ => None,
    }
}

/// The response that turns down `request`
fn refuse(request: &ProtocolRequest, reason: &str) -> ProtocolResponse {
    let reason = Some(reason.to_string());
    match request {
        ProtocolRequest::HandshakeRequest { transfer_id, .. } => {
            ProtocolResponse::HandshakeResponse {
                accepted: false,
                reason,
                transfer_id: Some(transfer_id.clone()),
            }
        }
        ProtocolRequest::FileChunk {
            transfer_id,
            chunk_index,
            ..
        } => ProtocolResponse::ChunkResponse {
            transfer_id: transfer_id.clone(),
            chunk_index: *chunk_index,
            success: false,
            error: reason,
        },
        ProtocolRequest::CancelTransfer { transfer_id } => ProtocolResponse::TransferComplete {
            transfer_id: transfer_id.clone(),
            success: false,
            error: reason,
        },
    }
}

#[async_trait]
impl NetworkService for LibP2pNetworkService {
    async fn start_listening(&self, port: u16) -> DomainResult<()> {
        self.start(port).await
    }

    async fn send_message(
        &self,
        peer_id: &crate::core::domain::PeerId,
        message: Vec<u8>,
    ) -> DomainResult<()> {
        // The only general-purpose channel is gossipsub, which would hand a
        // message meant for one peer to every subscriber.
        Err(format!(
            "Cannot send {} bytes to {}: direct messages are not supported yet",
            message.len(),
            peer_id.as_str()
        )
        .into())
    }

    async fn broadcast_message(&self, message: Vec<u8>) -> DomainResult<()> {
        self.publish_message("cipherstream-broadcast", message)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::traits::EventHandler;
    use crate::infrastructure::events::InMemoryEventPublisher;
    use libp2p::{
        core::{ConnectedPoint, Endpoint, transport::PortUse},
        swarm::{ConnectionId, FromSwarm, behaviour::ConnectionEstablished},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{OnceLock, Weak};

    /// A node that stays off the public DHT
    async fn offline_node_with(publisher: InMemoryEventPublisher) -> LibP2pNetworkService {
        let mut config = AppConfig::default();
        config.network.bootstrap_peers.clear();
        LibP2pNetworkService::new(Arc::new(config), Arc::new(publisher))
            .await
            .unwrap()
    }

    async fn offline_node() -> LibP2pNetworkService {
        offline_node_with(InMemoryEventPublisher::new()).await
    }

    /// Start `node` on a free port and return its loopback address
    async fn listen(node: &LibP2pNetworkService) -> Multiaddr {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap()
            .port();
        node.start(port).await.unwrap();
        format!("/ip4/127.0.0.1/tcp/{port}").parse().unwrap()
    }

    async fn wait_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(20), async {
            while !done().await {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
    }

    #[tokio::test]
    async fn listening_on_a_port_in_use_is_an_error() {
        let taken = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = taken.local_addr().unwrap().port();
        let error = offline_node().await.start(port).await.unwrap_err();
        assert!(error.to_string().contains("in use"), "{error}");
    }

    #[tokio::test]
    async fn two_nodes_cannot_share_a_port() {
        let (first, second) = (offline_node().await, offline_node().await);
        let Some(Protocol::Tcp(port)) = listen(&first).await.iter().nth(1) else {
            panic!("not a TCP address");
        };
        let error = second.start(port).await.unwrap_err();
        assert!(error.to_string().contains("in use"), "{error}");
    }

    #[tokio::test]
    async fn event_handlers_can_call_the_network_service() {
        /// Starts listening when it handles an event, and reports the result
        struct Reentrant {
            // The service owns its handlers, so this has to be a weak reference
            // for the service to ever be dropped
            node: Arc<OnceLock<Weak<LibP2pNetworkService>>>,
            done: mpsc::UnboundedSender<bool>,
        }

        #[async_trait]
        impl EventHandler for Reentrant {
            async fn handle_event(&self, _: DomainEvent) -> DomainResult<()> {
                // Other nodes on the network can cause events before we are ready
                if let Some(node) = self.node.get().and_then(Weak::upgrade) {
                    self.done.send(node.start(0).await.is_ok())?;
                }
                Ok(())
            }
        }

        let node = Arc::new(OnceLock::new());
        let (done, mut results) = mpsc::unbounded_channel();
        let publisher = InMemoryEventPublisher::new();
        publisher
            .subscribe(Box::new(Reentrant {
                node: node.clone(),
                done,
            }))
            .unwrap();
        let service = Arc::new(offline_node_with(publisher).await);
        let addr = listen(&service).await;
        assert!(node.set(Arc::downgrade(&service)).is_ok());

        let other = offline_node().await;
        other.connect_to_peer(addr).await.unwrap();
        let started = tokio::time::timeout(Duration::from_secs(20), results.recv()).await;
        assert_eq!(started.expect("the handler is stuck"), Some(true));

        // Without the service there is nothing left to publish events, so the
        // handler has to be dropped, which closes this channel
        drop(service);
        let closed = async { while results.recv().await.is_some() {} };
        let closed = tokio::time::timeout(Duration::from_secs(20), closed).await;
        closed.expect("the handler outlives the service");
    }

    #[tokio::test]
    async fn collecting_events_ends_on_time_despite_another_collector() {
        let node = offline_node().await;
        let long = Duration::from_secs(5);
        tokio::select! {
            biased;
            _ = node.collect_events_for(long) => panic!("the short collector took too long"),
            _ = node.collect_events_for(Duration::from_millis(10)) => {}
        }
    }

    #[tokio::test]
    async fn without_bootstrap_peers_the_dht_is_off() {
        let node = offline_node().await;
        let peer = PeerId::random();
        let addr: Multiaddr = "/ip4/192.0.2.1/tcp/1".parse().unwrap();
        assert!(node.find_closest_peers(peer).await.is_err());
        assert!(node.bootstrap_kademlia(vec![]).await.is_err());
        assert!(node.add_kademlia_address(peer, addr).await.is_err());
    }

    #[test]
    fn a_peer_cannot_fill_the_routing_table_with_addresses() {
        let local = PeerId::random();
        let peer = PeerId::random();
        let mut kademlia = Kademlia::new(local, kad::store::MemoryStore::new(local));
        let addresses = |kademlia: &mut Kademlia| -> Vec<Multiaddr> {
            let bucket = kademlia.kbucket(peer).unwrap();
            bucket
                .iter()
                .flat_map(|e| e.node.value.iter().cloned().collect::<Vec<_>>())
                .collect()
        };
        let addr = |host: u8, port: u16| -> Multiaddr {
            format!("/ip4/192.0.2.{host}/tcp/{port}").parse().unwrap()
        };

        // Few addresses are all kept, also when they are no longer advertised
        update_addresses(&mut kademlia, peer, vec![addr(1, 1)]);
        update_addresses(&mut kademlia, peer, vec![addr(1, 2)]);
        assert_eq!(addresses(&mut kademlia).len(), 2);

        for host in 2..50 {
            let advertised = (1..50).map(|port| addr(host, port)).collect();
            update_addresses(&mut kademlia, peer, advertised);
            let kept = addresses(&mut kademlia);
            assert_eq!(kept.len(), MAX_ADDRESSES_PER_PEER);
            assert!(kept.contains(&addr(host, 1).with_p2p(peer).unwrap()));
        }

        // Repeating an address must not push out more than one new address does
        let mut repeated = vec![addr(49, 8); 8];
        repeated.push(addr(50, 1));
        update_addresses(&mut kademlia, peer, repeated);
        let kept = addresses(&mut kademlia);
        assert_eq!(kept.len(), MAX_ADDRESSES_PER_PEER);
        assert!(kept.contains(&addr(50, 1).with_p2p(peer).unwrap()));
    }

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
        assert!(connect(&mut limits, peer, true));
        assert!(connect(&mut limits, peer, false));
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

    #[test]
    fn only_addresses_we_can_reach_are_dialable() {
        let peer = PeerId::random();
        let dialable = |addr: &str| {
            let addr: Multiaddr = addr.parse().unwrap();
            is_dialable(&addr.with_p2p(peer).unwrap())
        };
        assert!(dialable("/ip4/192.0.2.1/tcp/1"));
        assert!(dialable("/ip6/2001:db8::1/tcp/1"));
        assert!(dialable("/dns4/example.com/tcp/1"));
        assert!(!dialable("/ip4/127.0.0.1/tcp/1"));
        assert!(!dialable("/ip4/0.0.0.0/tcp/1"));
        assert!(!dialable("/ip4/192.0.2.1/udp/1/quic-v1"));
        assert!(!dialable("/ip4/192.0.2.1/tcp/1/ws"));
        assert!(!dialable(&format!(
            "/ip4/192.0.2.1/tcp/1/p2p/{}/p2p-circuit",
            PeerId::random()
        )));
    }

    #[tokio::test]
    async fn connections_are_tracked_and_file_requests_answered() {
        let (receiver, sender) = (offline_node().await, offline_node().await);
        let addr = listen(&receiver).await;

        sender.connect_to_peer(addr).await.unwrap();
        wait_until("both nodes are connected", async || {
            sender
                .get_connected_peers()
                .await
                .contains(&receiver.local_peer_id())
                && receiver
                    .get_connected_peers()
                    .await
                    .contains(&sender.local_peer_id())
        })
        .await;

        let request = ProtocolRequest::HandshakeRequest {
            filename: "a.txt".into(),
            filesize: 1,
            transfer_id: "t1".into(),
        };
        sender
            .send_file_request(receiver.local_peer_id(), request)
            .await
            .unwrap();
        wait_until("the request is refused", async || {
            let events = sender.collect_events_for(Duration::from_millis(100)).await;
            events.iter().any(|event| {
                matches!(
                    event,
                    NetworkEvent::FileTransferResponse {
                        response: ProtocolResponse::HandshakeResponse {
                            accepted: false,
                            ..
                        },
                        ..
                    }
                )
            })
        })
        .await;

        // Dropping the service has to stop its swarm and close the connections
        let sender_id = sender.local_peer_id();
        drop(sender);
        wait_until("the dropped node is disconnected", async || {
            !receiver.get_connected_peers().await.contains(&sender_id)
        })
        .await;
    }

    #[tokio::test]
    async fn equal_messages_are_all_delivered() {
        let (receiver, sender) = (offline_node().await, offline_node().await);
        let addr = listen(&receiver).await;
        for topic in ["a", "b"] {
            receiver.subscribe_topic(topic).await.unwrap();
        }
        sender.connect_to_peer(addr).await.unwrap();

        let mut received = HashMap::from([("a".to_string(), 0), ("b".to_string(), 0)]);
        wait_until("both topics got the same message twice", async || {
            // Fails until the sender has learned about the subscriptions
            for topic in ["a", "b"] {
                sender.publish_message(topic, b"hi".to_vec()).await.unwrap();
            }
            for event in receiver.collect_events_for(Duration::from_millis(50)).await {
                if let NetworkEvent::GossipMessage { from, topic, data } = event {
                    assert_eq!((from, &data[..]), (sender.local_peer_id(), &b"hi"[..]));
                    *received.get_mut(&topic).unwrap() += 1;
                }
            }
            received.values().all(|count| *count >= 2)
        })
        .await;
    }

    #[tokio::test]
    async fn collecting_too_many_events_keeps_the_most_recent_ones() {
        let (event_tx, event_rx) = broadcast::channel(EVENT_BUFFER * 2);
        let service = LibP2pNetworkService {
            command_tx: mpsc::unbounded_channel().0,
            event_rx: Mutex::new(event_rx),
            connected_peers: ConnectedPeers::default(),
            local_peer_id: PeerId::random(),
            dht_enabled: false,
        };
        let peers: Vec<_> = (0..EVENT_BUFFER + 10).map(|_| PeerId::random()).collect();
        for peer in &peers {
            event_tx.send(NetworkEvent::PeerDiscovered(*peer)).unwrap();
        }
        drop(event_tx);

        let events = service.collect_events_for(Duration::from_secs(20)).await;
        let collected: Vec<_> = events
            .into_iter()
            .map(|event| match event {
                NetworkEvent::PeerDiscovered(peer) => peer,
                other => panic!("unexpected event {other:?}"),
            })
            .collect();
        assert_eq!(collected, peers[10..]);
    }

    #[tokio::test]
    async fn direct_messages_are_refused_rather_than_broadcast() {
        let node = offline_node().await;
        let peer = crate::core::domain::PeerId::new("someone".into());
        assert!(node.send_message(&peer, b"secret".to_vec()).await.is_err());
    }

    #[tokio::test]
    async fn test_libp2p_network_service_creation() {
        let config = Arc::new(crate::infrastructure::config::AppConfig::default());
        let event_publisher = Arc::new(InMemoryEventPublisher::new());

        let network_service = LibP2pNetworkService::new(config, event_publisher).await;
        assert!(network_service.is_ok());

        if let Ok(service) = network_service {
            println!(
                "LibP2P service created with peer ID: {}",
                service.local_peer_id()
            );
        }
    }

    #[tokio::test]
    async fn test_libp2p_network_service_topics() {
        let config = Arc::new(crate::infrastructure::config::AppConfig::default());
        let event_publisher = Arc::new(InMemoryEventPublisher::new());

        if let Ok(service) = LibP2pNetworkService::new(config, event_publisher).await {
            assert!(service.subscribe_topic("test-topic").await.is_ok());
            assert!(
                service
                    .publish_message("test-topic", b"test message".to_vec())
                    .await
                    .is_ok()
            );
        }
    }
}
