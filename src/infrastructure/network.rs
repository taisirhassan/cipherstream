use crate::core::{
    domain::{DomainEvent, Peer},
    traits::{DomainResult, EventPublisher, NetworkService},
};
use crate::file_transfer::{
    DataReply, DataRequest, MessageCodec, Offer, OfferReply,
    fetch::CHUNKS_AT_ONCE,
    service::{MAX_DOWNLOADS, MAX_OFFERS, syncing::MAX_COPIED},
    types::{DATA_PROTOCOL, OFFER_PROTOCOL},
};
use crate::infrastructure::{config::AppConfig, data_dir::DataDir};
use async_trait::async_trait;
use futures::stream::StreamExt;
use libp2p::{
    Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder, TransportError,
    connection_limits::{self, ConnectionLimits},
    gossipsub, identify, identity, kad, mdns,
    multiaddr::Protocol,
    noise, ping,
    request_response::{
        self, InboundRequestId, OutboundFailure, OutboundRequestId, ResponseChannel,
    },
    swarm::{
        ConnectionId, NetworkBehaviour, SwarmEvent,
        behaviour::toggle::Toggle,
        dial_opts::{DialOpts, PeerCondition},
    },
    tcp, yamux,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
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
        /// Closes connections to peers that went away without saying so
        pub ping: ping::Behaviour,
        pub offers: Requests<Offer, OfferReply>,
        pub data: Requests<DataRequest, DataReply>,
        /// Off when `local_discovery` is not configured
        pub mdns: Toggle<mdns::tokio::Behaviour>,
        /// Off when no bootstrap peers are configured
        pub kademlia: Toggle<Kademlia>,
    }
}

type Kademlia = kad::Behaviour<kad::store::MemoryStore>;
type Requests<Request, Response> = request_response::Behaviour<MessageCodec<Request, Response>>;

/// Tells peers that we run CipherStream
const PROTOCOL_VERSION: &str = "/cipherstream/1.0.0";

/// How many unread events are kept. Beyond that, network events push out the
/// oldest one, and domain events are dropped.
const EVENT_BUFFER: usize = 1024;

/// Two peers that dial each other at the same time end up with two connections
const MAX_CONNECTIONS_PER_PEER: u32 = 2;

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
const MAX_DATA_STREAMS: usize = 2 * ((MAX_DOWNLOADS + MAX_COPIED) * CHUNKS_AT_ONCE + MAX_OFFERS);

/// Requests for data that are answered at a time. That takes until the peer has
/// read the answer, and anybody may request what is shared, so this is what
/// limits how much memory that takes up. More are dropped.
const MAX_ANSWERS: usize = 256;

const DATA_TIMEOUT: Duration = Duration::from_secs(60);

/// Requests from other peers that wait to be handled. More are dropped.
const REQUEST_BUFFER: usize = 256;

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
    GossipMessage {
        from: PeerId,
        topic: String,
        data: Vec<u8>,
    },
}

/// A request from another peer. Dropping the channel tells that peer that there
/// will be no answer.
#[derive(Debug)]
pub enum IncomingRequest {
    Offer(PeerId, Offer, ResponseChannel<OfferReply>),
    Data(PeerId, DataRequest, ResponseChannel<DataReply>),
}

/// Why a request to another peer has no answer
#[derive(Debug, thiserror::Error)]
pub enum RequestError {
    #[error("the peer does not run a compatible version of CipherStream")]
    Unsupported,
    /// Trying again later may help
    #[error("{0}")]
    Lost(String),
}

type Outcome<T> = oneshot::Sender<Result<T, RequestError>>;

/// Where the outcome of a command goes. The caller may have stopped waiting, in
/// which case nobody needs it.
type Reply<T> = oneshot::Sender<DomainResult<T>>;

/// Commands for the task that owns the swarm
#[derive(Debug)]
enum NetworkCommand {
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

/// What we know about a peer that is connected or on the local network
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerStatus {
    pub id: String,
    /// Where the peer accepts connections, as far as we know. If it connected to
    /// us, that does not tell.
    pub addresses: Vec<String>,
    pub connected: bool,
    /// Found on the local network
    pub local: bool,
    /// Runs CipherStream, as opposed to other software on the public DHT. Only
    /// known while connected.
    pub cipherstream: bool,
}

/// What other peers need to know to connect to this node
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeStatus {
    pub peer_id: String,
    /// Each one ends in the peer ID, and is accepted by [`parse_peer`]
    pub addresses: Vec<String>,
}

/// Network service implementation using libp2p.
///
/// The swarm runs on its own task, which stops when this service is dropped.
pub struct LibP2pNetworkService {
    command_tx: mpsc::UnboundedSender<NetworkCommand>,
    event_rx: Mutex<broadcast::Receiver<NetworkEvent>>,
    request_rx: std::sync::Mutex<Option<mpsc::Receiver<IncomingRequest>>>,
    local_peer_id: PeerId,
}

impl LibP2pNetworkService {
    /// Create a network service with a new identity, so with a new peer ID
    pub async fn new(
        config: Arc<AppConfig>,
        event_publisher: Arc<dyn EventPublisher>,
    ) -> DomainResult<Self> {
        let identity = identity::Keypair::generate_ed25519();
        Self::build(config, event_publisher, identity, None)
    }

    /// Create a network service with the identity that is kept in `dir`
    pub async fn with_data_dir(
        config: Arc<AppConfig>,
        event_publisher: Arc<dyn EventPublisher>,
        dir: Arc<DataDir>,
    ) -> DomainResult<Self> {
        Self::build(config, event_publisher, dir.identity()?, Some(dir))
    }

    fn build(
        config: Arc<AppConfig>,
        event_publisher: Arc<dyn EventPublisher>,
        local_key: identity::Keypair,
        data_dir: Option<Arc<DataDir>>,
    ) -> DomainResult<Self> {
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
            PROTOCOL_VERSION.to_string(),
            local_key.public(),
        ));

        // Configure request-response for file transfers
        let full = request_response::ProtocolSupport::Full;
        let offers = Requests::new(
            [(StreamProtocol::new(OFFER_PROTOCOL), full.clone())],
            request_response::Config::default()
                .with_request_timeout(OFFER_TIMEOUT)
                .with_max_concurrent_streams(MAX_OFFER_STREAMS),
        );
        let data = Requests::new(
            [(StreamProtocol::new(DATA_PROTOCOL), full)],
            request_response::Config::default()
                .with_request_timeout(DATA_TIMEOUT)
                .with_max_concurrent_streams(MAX_DATA_STREAMS),
        );

        // Configure mDNS for local peer discovery
        let mdns = config
            .network
            .local_discovery
            .then(|| mdns::tokio::Behaviour::new(mdns::Config::default(), local_peer_id))
            .transpose()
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
            ping: ping::Behaviour::default(),
            offers,
            data,
            mdns: mdns.into(),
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
        let (request_tx, request_rx) = mpsc::channel(REQUEST_BUFFER);

        let task = SwarmTask {
            swarm,
            event_tx,
            domain_event_tx,
            request_tx,
            offers: HashMap::new(),
            data_requests: HashMap::new(),
            answers: HashSet::new(),
            bootstrapped: !dht_enabled,
            connections: HashMap::new(),
            local_peers: HashMap::new(),
            cipherstream_peers: HashSet::new(),
            dials: HashMap::new(),
            lookups: HashMap::new(),
            _data_dir: data_dir,
        };
        tokio::spawn(task.run(command_rx));
        tokio::spawn(publish_domain_events(domain_event_rx, event_publisher));

        Ok(Self {
            command_tx,
            event_rx: Mutex::new(event_rx),
            request_rx: std::sync::Mutex::new(Some(request_rx)),
            local_peer_id,
        })
    }

    /// Have the swarm task run a command, and wait for the outcome
    async fn run<T>(&self, command: impl FnOnce(Reply<T>) -> NetworkCommand) -> DomainResult<T> {
        let (reply, outcome) = oneshot::channel();
        // If the task is gone, this drops the command and with it the reply
        let _ = self.command_tx.send(command(reply));
        outcome.await.map_err(|_| "Network task stopped")?
    }

    /// Start listening on `port` (0 picks a free one), returning once it is bound
    pub async fn start(&self, port: u16) -> DomainResult<()> {
        self.run(|reply| NetworkCommand::Listen(port, reply)).await
    }

    /// Connect to a peer, returning once the connection is open.
    ///
    /// An address of only `/p2p/<peer ID>` connects to a peer found on the local
    /// network, or looks up its address in the DHT.
    pub async fn connect_to_peer(&self, addr: Multiaddr) -> DomainResult<PeerId> {
        self.run(|reply| NetworkCommand::Connect(addr, reply)).await
    }

    /// Offer a file to a peer. That is answered once the transfer has ended.
    pub async fn offer(&self, peer_id: PeerId, offer: Offer) -> Result<OfferReply, RequestError> {
        self.request(|outcome| NetworkCommand::Offer(peer_id, offer, outcome))
            .await
    }

    /// Get data of a file that a peer has offered, or withdraw our own offer
    pub async fn request_data(
        &self,
        peer_id: PeerId,
        request: DataRequest,
    ) -> Result<DataReply, RequestError> {
        self.request(|outcome| NetworkCommand::RequestData(peer_id, request, outcome))
            .await
    }

    async fn request<T>(
        &self,
        command: impl FnOnce(Outcome<T>) -> NetworkCommand,
    ) -> Result<T, RequestError> {
        let (outcome, result) = oneshot::channel();
        let _ = self.command_tx.send(command(outcome));
        let stopped = |_| RequestError::Lost("Network task stopped".into());
        result.await.map_err(stopped)?
    }

    /// The requests that other peers make. Only the first caller gets these, and
    /// until then they are kept waiting.
    pub fn take_requests(&self) -> Option<mpsc::Receiver<IncomingRequest>> {
        self.request_rx.lock().unwrap().take()
    }

    /// Answer an offer from [`Self::take_requests`]
    pub fn reply_to_offer(&self, channel: ResponseChannel<OfferReply>, reply: OfferReply) {
        let command = NetworkCommand::ReplyToOffer(channel, reply);
        let _ = self.command_tx.send(command);
    }

    /// Answer a request for data from [`Self::take_requests`]
    pub fn reply_with_data(&self, channel: ResponseChannel<DataReply>, reply: DataReply) {
        let command = NetworkCommand::ReplyWithData(channel, reply);
        let _ = self.command_tx.send(command);
    }

    /// Subscribe to a gossipsub topic
    pub async fn subscribe_topic(&self, topic: &str) -> DomainResult<()> {
        self.run(|reply| NetworkCommand::SubscribeTopic(topic.to_string(), reply))
            .await
    }

    /// Publish a message to a gossipsub topic. Fails if no connected peer has
    /// subscribed to it.
    pub async fn publish_message(&self, topic: &str, data: Vec<u8>) -> DomainResult<()> {
        self.run(|reply| NetworkCommand::PublishMessage {
            topic: topic.to_string(),
            data,
            reply,
        })
        .await
    }

    /// Get the peers that are connected or on the local network
    pub async fn peers(&self) -> DomainResult<Vec<PeerStatus>> {
        self.run(NetworkCommand::ListPeers).await
    }

    /// Get the peer ID and addresses of this node
    pub async fn status(&self) -> DomainResult<NodeStatus> {
        let addresses = self.run(NetworkCommand::ListAddresses).await?;
        Ok(NodeStatus {
            peer_id: self.local_peer_id.to_string(),
            addresses: addresses
                .into_iter()
                .map(|addr| addr.with(Protocol::P2p(self.local_peer_id)).to_string())
                .collect(),
        })
    }

    /// Get local peer ID
    pub fn local_peer_id(&self) -> PeerId {
        self.local_peer_id
    }

    // Advanced peer discovery methods. These fail if the DHT is off, see
    // `NetworkConfig::bootstrap_peers`.

    /// Bootstrap the Kademlia DHT with known peers
    pub async fn bootstrap_kademlia(&self, bootstrap_peers: Vec<Multiaddr>) -> DomainResult<()> {
        self.run(|reply| NetworkCommand::BootstrapKademlia(bootstrap_peers, reply))
            .await
    }

    /// Start looking for the peers closest to a target peer ID using Kademlia.
    /// They are reported as [`NetworkEvent::PeerDiscovered`].
    pub async fn find_closest_peers(&self, target: PeerId) -> DomainResult<()> {
        self.run(|reply| NetworkCommand::FindClosestPeers(target, reply))
            .await
    }

    /// Add a peer address to the Kademlia routing table
    pub async fn add_kademlia_address(&self, peer_id: PeerId, addr: Multiaddr) -> DomainResult<()> {
        self.run(|reply| NetworkCommand::AddKademliaAddress(peer_id, addr, reply))
            .await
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
    request_tx: mpsc::Sender<IncomingRequest>,
    /// Callers waiting for an answer from another peer
    offers: HashMap<OutboundRequestId, Outcome<OfferReply>>,
    data_requests: HashMap<OutboundRequestId, Outcome<DataReply>>,
    /// The requests for data that we are answering, see [`MAX_ANSWERS`]
    answers: HashSet<InboundRequestId>,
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
    async fn run(mut self, mut command_rx: mpsc::UnboundedReceiver<NetworkCommand>) {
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
                    if limit_answers(&mut self.answers, &event) {
                        handle_request_event(
                            event,
                            &mut self.data_requests,
                            &self.request_tx,
                            IncomingRequest::Data,
                        );
                    }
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

/// Read a peer that a user entered, either as a peer ID or as an address
pub fn parse_peer(peer: &str) -> DomainResult<Multiaddr> {
    if peer.starts_with('/') {
        Ok(peer
            .parse()
            .map_err(|e| format!("Not a valid address: {peer} ({e})"))?)
    } else {
        let peer_id: PeerId = peer
            .parse()
            .map_err(|e| format!("Not a valid peer ID: {peer} ({e})"))?;
        Ok(Protocol::P2p(peer_id).into())
    }
}

/// The peer ID at the end of an address, if it has one
fn peer_id_of(addr: &Multiaddr) -> Option<PeerId> {
    match addr.iter().last() {
        Some(Protocol::P2p(peer_id)) => Some(peer_id),
        _ => None,
    }
}

/// Keep track of the requests that are being answered. Returns false if this is
/// one too many, and has to be dropped.
fn limit_answers(
    answers: &mut HashSet<InboundRequestId>,
    event: &request_response::Event<DataRequest, DataReply>,
) -> bool {
    use request_response::{Event, Message};
    match event {
        // Has to arrive, and the answer takes up no memory to speak of
        Event::Message {
            message:
                Message::Request {
                    request: DataRequest::Withdraw(_),
                    ..
                },
            ..
        } => true,
        Event::Message {
            message: Message::Request { request_id, .. },
            ..
        } => answers.len() < MAX_ANSWERS && answers.insert(*request_id),
        // One of these follows every request, even if it is dropped
        Event::ResponseSent { request_id, .. } | Event::InboundFailure { request_id, .. } => {
            answers.remove(request_id);
            true
        }
        _ => true,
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
    use crate::file_transfer::{Query, files::ChunkHashes};
    use crate::infrastructure::events::InMemoryEventPublisher;
    use futures::stream::FuturesUnordered;
    use libp2p::{
        core::{ConnectedPoint, Endpoint, transport::PortUse},
        swarm::{FromSwarm, behaviour::ConnectionEstablished},
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{OnceLock, Weak};

    /// A node that does not look for others, such as those of other tests
    async fn offline_node_with(publisher: InMemoryEventPublisher) -> LibP2pNetworkService {
        let mut config = AppConfig::default();
        config.network.bootstrap_peers.clear();
        config.network.local_discovery = false;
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

        let connected = sender.connect_to_peer(addr.clone()).await.unwrap();
        assert_eq!(connected, receiver.local_peer_id());
        // The receiver only sees a port that does not accept connections. It can
        // know a better one, from the local network.
        let dialed = addr.clone().with(Protocol::P2p(connected)).to_string();
        // Connecting again uses the same connection
        assert_eq!(sender.connect_to_peer(addr).await.unwrap(), connected);
        let peers = sender.peers().await.unwrap();
        let addresses = peers.iter().flat_map(|p| &p.addresses);
        assert_eq!(addresses.filter(|a| **a == dialed).count(), 1);
        for peer in receiver.peers().await.unwrap() {
            assert!(!peer.addresses.iter().any(|a| a.contains("127.0.0.1")));
        }
        wait_until("both nodes know each other", async || {
            let sees = async |node: &LibP2pNetworkService, other: PeerId| {
                let peers = node.peers().await.unwrap();
                let mut peers = peers.iter().filter(|p| p.id == other.to_string());
                peers.any(|p| p.connected && p.cipherstream)
            };
            sees(&sender, receiver.local_peer_id()).await
                && sees(&receiver, sender.local_peer_id()).await
        })
        .await;

        let mut requests = receiver.take_requests().unwrap();
        assert!(receiver.take_requests().is_none());
        let offer = Offer {
            id: 1,
            file: ChunkHashes::from_pages(0, &[]).unwrap().id(),
            name: "a.txt".into(),
            size: 0,
        };
        for reply in [Some(OfferReply::Received), None] {
            let answer = async {
                let Some(IncomingRequest::Offer(peer, request, channel)) = requests.recv().await
                else {
                    panic!("not an offer");
                };
                assert_eq!(peer, sender.local_peer_id());
                assert_eq!(request, offer);
                if let Some(reply) = reply.clone() {
                    receiver.reply_to_offer(channel, reply);
                }
            };
            let (outcome, ()) = tokio::join!(sender.offer(connected, offer.clone()), answer);
            match reply {
                Some(reply) => assert_eq!(outcome.unwrap(), reply),
                None => assert!(matches!(outcome, Err(RequestError::Lost(_)))),
            }
        }

        // Dropping the service has to stop its swarm and close the connections
        let sender_id = sender.local_peer_id().to_string();
        drop(sender);
        wait_until("the dropped node is disconnected", async || {
            let peers = receiver.peers().await.unwrap();
            // It can still be listed as a local peer until its mDNS record expires
            !peers.iter().any(|p| p.id == sender_id && p.connected)
        })
        .await;
    }

    #[tokio::test]
    async fn only_some_requests_are_answered_at_a_time() {
        let node = offline_node().await;
        let addr = listen(&node).await;
        let mut requests = node.take_requests().unwrap();
        // One peer cannot make that many
        let mut peers = Vec::new();
        for _ in 0..=MAX_ANSWERS / MAX_DATA_STREAMS {
            let peer = offline_node().await;
            peer.connect_to_peer(addr.clone()).await.unwrap();
            peers.push(peer);
        }
        let id = node.local_peer_id();
        let request = |i: usize| {
            let request = DataRequest::Search(Query::Name(i.to_string()));
            peers[i % peers.len()].request_data(id, request)
        };

        let mut replies: FuturesUnordered<_> = (0..MAX_ANSWERS + 5).map(request).collect();
        let mut channels = Vec::new();
        let mut dropped = 0;
        while channels.len() < MAX_ANSWERS || dropped < 5 {
            tokio::select! {
                Some(IncomingRequest::Data(_, _, channel)) = requests.recv() => {
                    channels.push(channel);
                }
                Some(reply) = replies.next() => {
                    assert!(matches!(reply, Err(RequestError::Lost(_))));
                    dropped += 1;
                }
            }
        }
        assert_eq!((channels.len(), dropped), (MAX_ANSWERS, 5));
        // Offers can still be cancelled
        let answer = async {
            let request = requests.recv().await;
            let Some(IncomingRequest::Data(_, DataRequest::Withdraw(7), channel)) = request else {
                panic!("not cancelled");
            };
            node.reply_with_data(channel, DataReply::Withdrawn);
        };
        let withdraw = peers[0].request_data(id, DataRequest::Withdraw(7));
        let (reply, ()) = tokio::join!(withdraw, answer);
        assert_eq!(reply.unwrap(), DataReply::Withdrawn);

        // Both an answer and the lack of one make room for others
        for (i, channel) in channels.into_iter().enumerate() {
            if i % 2 == 0 {
                node.reply_with_data(channel, DataReply::Withdrawn);
            }
        }
        while replies.next().await.is_some() {}
        for _ in 0..2 {
            let mut replies: FuturesUnordered<_> = (0..MAX_ANSWERS).map(request).collect();
            while !replies.is_empty() {
                tokio::select! {
                    Some(IncomingRequest::Data(_, _, channel)) = requests.recv() => {
                        node.reply_with_data(channel, DataReply::Withdrawn);
                    }
                    Some(reply) = replies.next() => assert_eq!(reply.unwrap(), DataReply::Withdrawn),
                }
            }
        }
    }

    #[tokio::test]
    async fn connecting_reports_failures() {
        let (node, other) = (offline_node().await, offline_node().await);
        let addr = listen(&other).await;

        let ourselves = Protocol::P2p(node.local_peer_id()).into();
        assert!(node.connect_to_peer(ourselves).await.is_err());

        // Not on the local network, and there is no DHT to look it up in
        let unknown = Protocol::P2p(PeerId::random());
        assert!(node.connect_to_peer(unknown.clone().into()).await.is_err());

        // Somebody else answers at this address
        assert!(node.connect_to_peer(addr.with(unknown)).await.is_err());

        // Nobody answers
        let closed = std::net::TcpListener::bind("127.0.0.1:0")
            .and_then(|l| l.local_addr())
            .unwrap();
        let addr = Multiaddr::from(closed.ip()).with(Protocol::Tcp(closed.port()));
        assert!(node.connect_to_peer(addr).await.is_err());
    }

    #[test]
    fn peers_can_be_entered_as_id_or_address() {
        let id = PeerId::random();
        let parsed = parse_peer(&id.to_string()).unwrap();
        assert_eq!(parsed.to_string(), format!("/p2p/{id}"));
        let addr = format!("/ip4/192.0.2.1/tcp/1/p2p/{id}");
        assert_eq!(parse_peer(&addr).unwrap().to_string(), addr);
        assert!(parse_peer("").is_err());
        assert!(parse_peer("192.0.2.1").is_err());
        assert!(parse_peer("/ip4/nonsense").is_err());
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
                let _ = sender.publish_message(topic, b"hi".to_vec()).await;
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
            request_rx: Default::default(),
            local_peer_id: PeerId::random(),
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
    async fn publishing_to_nobody_is_an_error() {
        let node = offline_node().await;
        // Our own subscription does not count
        node.subscribe_topic("test-topic").await.unwrap();
        let result = node.publish_message("test-topic", b"hi".to_vec()).await;
        assert!(result.is_err());
    }
}
