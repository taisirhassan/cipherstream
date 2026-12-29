//! Connects the node to its peers.
//!
//! This is what the rest of the program uses. The swarm itself belongs to a task,
//! see `swarm`, which speaks the protocols in `behaviour`.

mod addresses;
mod behaviour;
mod swarm;

pub use self::addresses::parse_peer;
use self::behaviour::build_swarm;
use self::swarm::{NetworkCommand, Outcome, Reply, SwarmTask, publish_domain_events};
use crate::core::traits::{DomainResult, EventPublisher, NetworkService};
use crate::infrastructure::{config::AppConfig, data_dir::DataDir};
use crate::protocol::{DataReply, DataRequest, Offer, OfferReply};
use async_trait::async_trait;
use libp2p::{Multiaddr, PeerId, identity, multiaddr::Protocol, request_response::ResponseChannel};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tracing::{info, warn};

/// How many unread events are kept. Beyond that, network events push out the
/// oldest one, and domain events are dropped.
const EVENT_BUFFER: usize = 1024;

/// Requests from other peers that wait to be handled. More are dropped.
const REQUEST_BUFFER: usize = 256;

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
        let swarm = build_swarm(&config.network, local_key)?;

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let (event_tx, event_rx) = broadcast::channel(EVENT_BUFFER);
        let (domain_event_tx, domain_event_rx) = mpsc::channel(EVENT_BUFFER);
        let (request_tx, request_rx) = mpsc::channel(REQUEST_BUFFER);

        let task = SwarmTask::new(swarm, event_tx, domain_event_tx, request_tx, data_dir);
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
    use crate::core::{domain::DomainEvent, traits::EventHandler};
    use crate::infrastructure::events::InMemoryEventPublisher;
    use crate::protocol::ContentId;
    use std::collections::HashMap;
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
            file: ContentId([0; 32]),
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
