//! Transfers files between real nodes in this process.

use cipherstream::{
    Access, AppConfig, DomainResult, LibP2pNetworkService,
    file_transfer::{
        AcceptPolicy, Direction, Folder, FolderState, FoundFile, OwnFile, Transfer, TransferState,
        Transfers,
        files::{ChunkHashes, SourceFile},
    },
    infrastructure::{
        data_dir::DataDir,
        network::{IncomingRequest, Relay},
    },
    node::Node,
    protocol::{
        CHUNK_SIZE, ContentId, DataReply, DataRequest, MAX_FILE_SIZE, Offer, OfferReply, Query,
        SharedFile,
    },
};
use libp2p::{Multiaddr, identity::Keypair, multiaddr::Protocol};
use std::cell::Cell;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

const TIMEOUT: Duration = Duration::from_secs(60);

fn everyone() -> AcceptPolicy {
    AcceptPolicy {
        everyone: true,
        ..AcceptPolicy::default()
    }
}

fn ask() -> AcceptPolicy {
    AcceptPolicy {
        ask: true,
        ..AcceptPolicy::default()
    }
}

/// For a node that does not look for others, such as those of other tests
fn config(dir: &Path, port: u16) -> Arc<AppConfig> {
    let mut config = AppConfig {
        default_port: port,
        data_directory: dir.to_path_buf(),
        download_directory: dir.join("downloads"),
        ..AppConfig::default()
    };
    config.network.stay_local();
    config.network.local_discovery = false;
    Arc::new(config)
}

struct Peer {
    node: Node,
    addr: Multiaddr,
    dir: TempDir,
}

impl Peer {
    async fn start(policy: AcceptPolicy) -> Self {
        Self::start_in(tempfile::tempdir().unwrap(), 0, policy).await
    }

    async fn start_in(dir: TempDir, port: u16, policy: AcceptPolicy) -> Self {
        // It is locked until a node that ran there before has stopped
        let mut data_dir = DataDir::open(dir.path());
        let deadline = std::time::Instant::now() + TIMEOUT;
        while data_dir.is_err() && std::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
            data_dir = DataDir::open(dir.path());
        }
        let config = config(dir.path(), port);
        let node = Node::start(config, data_dir.unwrap(), policy);
        let node = node.await.unwrap();
        let addr = address(node.network()).await;
        Self { node, addr, dir }
    }

    /// Stop the node and start it again, with the same identity and address
    async fn restart(self, policy: AcceptPolicy) -> Self {
        let port = self.addr.iter().find_map(|part| match part {
            Protocol::Tcp(port) => Some(port),
            _ => None,
        });
        drop(self.node);
        Self::start_in(self.dir, port.unwrap(), policy).await
    }

    fn transfers(&self) -> &Transfers {
        self.node.transfers()
    }

    /// Create a file to send
    fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
        let path = self.dir.path().join(name);
        fs::write(&path, contents).unwrap();
        path
    }

    async fn send(&self, path: &Path, to: &Peer) -> u64 {
        let transfer = self.transfers().send(path.into(), to.addr.clone());
        transfer.await.unwrap()
    }

    fn id(&self) -> String {
        self.node.network().local_peer_id().to_string()
    }

    /// Share a file with everybody
    async fn share(&self, path: PathBuf) -> DomainResult<OwnFile> {
        self.transfers().share(path, Access::Everyone).await
    }

    async fn search(&self, name: &str, from: &[&Peer]) -> Vec<FoundFile> {
        let from: Vec<_> = from.iter().map(|peer| peer.addr.clone()).collect();
        let found = self.transfers().search(Query::Name(name.into()), &from);
        found.await.unwrap()
    }

    /// Get a shared file, given by its ID
    async fn get(&self, file: &str, from: &[&Peer]) -> Result<u64, String> {
        let from = from.iter().map(|peer| peer.addr.clone()).collect();
        let file = ContentId::from_hex(file).unwrap();
        let id = self.transfers().get_shared(file, from, None).await;
        id.map_err(|e| e.to_string())
    }

    /// Wait until a transfer is in a state, or fail if it ends in another one
    async fn wait_for(&self, id: u64, wanted: impl Fn(&Transfer) -> bool) -> Transfer {
        let mut changes = self.transfers().changes();
        let transfer = async {
            loop {
                changes.borrow_and_update();
                let transfer = self.transfers().get(id).unwrap();
                if wanted(&transfer) {
                    return transfer;
                }
                assert!(!transfer.state.has_ended(), "{transfer:?}");
                changes.changed().await.unwrap();
            }
        };
        let transfer = tokio::time::timeout(TIMEOUT, transfer).await;
        transfer.unwrap_or_else(|_| panic!("timed out: {:?}", self.transfers().list()))
    }

    async fn end_of(&self, id: u64) -> Transfer {
        self.wait_for(id, |transfer| transfer.state.has_ended())
            .await
    }

    /// Wait until this peer is offered its `count`th file
    async fn offered(&self, count: usize) -> Transfer {
        let mut changes = self.transfers().changes();
        let transfer = async {
            loop {
                changes.borrow_and_update();
                let mut transfers = self.transfers().list();
                transfers.retain(|transfer| transfer.direction == Direction::Receiving);
                if transfers.len() >= count {
                    return transfers.remove(count - 1);
                }
                changes.changed().await.unwrap();
            }
        };
        let transfer = tokio::time::timeout(TIMEOUT, transfer).await;
        transfer.expect("no offer arrived")
    }

    /// The names of the files that were received
    fn downloads(&self) -> Vec<String> {
        files_in(&self.dir.path().join("downloads"))
    }

    /// Those of the files that are not complete
    fn partial_downloads(&self) -> Vec<String> {
        let dir = self.dir.path().join("downloads/.cipherstream-partial");
        let mut names = files_in(&dir);
        names.retain(|name| name != "lock");
        names
    }
}

fn files_in(dir: &Path) -> Vec<String> {
    let entries = fs::read_dir(dir).unwrap().map(Result::unwrap);
    let files = entries.filter(|entry| entry.file_type().unwrap().is_file());
    let mut names: Vec<_> = files
        .map(|entry| entry.file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

async fn address(network: &LibP2pNetworkService) -> Multiaddr {
    let address = async {
        loop {
            // Becomes known shortly after the node has started
            let addresses = network.status().await.unwrap().addresses;
            if let Some(addr) = addresses.iter().find(|addr| addr.contains("/tcp/")) {
                return addr.parse().unwrap();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    let address = tokio::time::timeout(TIMEOUT, address).await;
    address.expect("no address")
}

/// Contents of which every part is different
fn contents(size: usize) -> Vec<u8> {
    let numbers = (0..size.div_ceil(8) as u64).flat_map(|i| i.to_le_bytes());
    numbers.take(size).collect()
}

fn refused(reason: &str) -> TransferState {
    TransferState::Refused(reason.into())
}

fn failed(reason: &str) -> TransferState {
    TransferState::Failed(reason.into())
}

#[tokio::test(flavor = "multi_thread")]
async fn files_arrive_as_they_were_sent() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(everyone()).await);
    let sizes = [0, 1, CHUNK_SIZE, CHUNK_SIZE + 1, 9 * CHUNK_SIZE - 1];
    for (i, size) in sizes.into_iter().enumerate() {
        let contents = contents(size);
        let file = sender.file("ünï cödé.bin", &contents);
        let id = sender.send(&file, &receiver).await;
        let sent = sender.end_of(id).await;
        assert_eq!(sent.state, TransferState::Done, "{size} bytes");
        assert_eq!((sent.done, sent.size), (size as u64, size as u64));

        let received = receiver.offered(i + 1).await;
        assert_eq!(received.state, TransferState::Done);
        assert_eq!((received.done, received.size), (size as u64, size as u64));
        assert_eq!(received.name, "ünï cödé.bin");
        let sender_id = sender.node.network().local_peer_id().to_string();
        assert_eq!(received.peer, sender_id);
        assert!(fs::read(received.path.unwrap()).unwrap() == contents);
    }
    // Nothing was overwritten, and nothing temporary is left
    let downloads = receiver.downloads();
    assert_eq!(downloads.len(), sizes.len(), "{downloads:?}");
    assert!(downloads.iter().all(|name| !name.starts_with('.')));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_can_be_sent_through_a_relay() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = DataDir::open(dir.path()).unwrap();
    let id = data_dir.identity().unwrap().public().to_peer_id();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .unwrap()
        .port();
    let relay = Relay::new(port, &Access::Everyone, data_dir).unwrap();
    let _relay = tokio::spawn(relay.run());
    let relay: Multiaddr = format!("/ip4/127.0.0.1/tcp/{port}/p2p/{id}")
        .parse()
        .unwrap();

    let peer = async |policy| {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Arc::unwrap_or_clone(config(dir.path(), 0));
        config.network.relays = vec![relay.clone()];
        // This leaves no room for a direct connection
        config.network.max_connections = 2;
        let data_dir = DataDir::open(dir.path()).unwrap();
        let node = Node::start(Arc::new(config), data_dir, policy)
            .await
            .unwrap();
        let id = node.network().local_peer_id();
        let addr = relay
            .clone()
            .with(Protocol::P2pCircuit)
            .with(Protocol::P2p(id));
        Peer { node, addr, dir }
    };
    let (sender, receiver) = (peer(ask()).await, peer(everyone()).await);
    let contents = contents(20 * CHUNK_SIZE + 1);
    let file = sender.file("a.bin", &contents);
    // The receiver may not have reached the relay yet
    let send = async || {
        let send = sender.transfers().send(file.clone(), receiver.addr.clone());
        send.await.ok()
    };
    let id = tokio::time::timeout(TIMEOUT, async {
        loop {
            match send().await {
                Some(id) => return id,
                None => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    });
    let sent = sender.end_of(id.await.unwrap()).await;
    assert_eq!(sent.state, TransferState::Done);
    let received = receiver.offered(1).await;
    assert!(fs::read(received.path.unwrap()).unwrap() == contents);
    let peers = sender.node.network().peers().await.unwrap();
    let mut peers = peers.iter().filter(|peer| peer.id == receiver.id());
    assert!(peers.next().unwrap().relayed);
}

#[tokio::test(flavor = "multi_thread")]
async fn many_files_can_be_sent_at_once_in_both_directions() {
    let (a, b) = (Peer::start(everyone()).await, Peer::start(everyone()).await);
    let mut transfers = Vec::new();
    // More than are allowed at a time, with more chunks than are requested at a time
    for i in 10..30 {
        let mut contents = contents(6 * CHUNK_SIZE);
        contents[0] = i;
        for (from, to) in [(&a, &b), (&b, &a)] {
            let file = from.file(&format!("{i}.bin"), &contents);
            let id = from.send(&file, to).await;
            // Nothing gets in the way of anything else. It would take a second to
            // continue, so we would notice.
            let calm = |transfer: &Transfer| {
                assert_ne!(transfer.state, TransferState::Interrupted);
                transfer.state.has_ended()
            };
            transfers.push(from.wait_for(id, calm));
        }
    }
    for end in futures::future::join_all(transfers).await {
        assert_eq!(end.state, TransferState::Done);
    }
    let expected: Vec<_> = (10..30).map(|i| format!("{i}.bin")).collect();
    assert_eq!(a.downloads(), expected);
    assert_eq!(b.downloads(), expected);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_receiver_decides() {
    let sender = Peer::start(AcceptPolicy::default()).await;
    let file = sender.file("a.txt", b"hello");

    // By default nobody may send anything
    let receiver = Peer::start(AcceptPolicy::default()).await;
    let id = sender.send(&file, &receiver).await;
    let end = sender.end_of(id).await.state;
    assert_eq!(end, refused("the receiver does not accept files from you"));
    assert!(receiver.transfers().list().is_empty());

    // Unless it is somebody we know
    let trusted = AcceptPolicy {
        peers: [sender.node.network().local_peer_id()].into(),
        ..AcceptPolicy::default()
    };
    let receiver = Peer::start(trusted).await;
    let id = sender.send(&file, &receiver).await;
    assert_eq!(sender.end_of(id).await.state, TransferState::Done);
    assert_eq!(receiver.downloads(), ["a.txt"]);

    // Or the user agrees
    let receiver = Peer::start(ask()).await;
    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(1).await;
    assert_eq!(offer.state, TransferState::Asking);
    assert!(receiver.downloads().is_empty());
    receiver.transfers().answer(offer.id, false).unwrap();
    assert_eq!(sender.end_of(id).await.state, refused("declined"));
    assert_eq!(receiver.end_of(offer.id).await.state, refused("declined"));
    assert!(receiver.transfers().answer(offer.id, true).is_err());
    assert!(receiver.downloads().is_empty());

    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(2).await;
    receiver.transfers().answer(offer.id, true).unwrap();
    // There is just one answer
    assert!(receiver.transfers().answer(offer.id, false).is_err());
    assert_eq!(sender.end_of(id).await.state, TransferState::Done);
    assert_eq!(receiver.downloads(), ["a.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_wait_until_others_are_answered_and_can_all_be_cancelled() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let mut transfers = Vec::new();
    for i in 0..12 {
        let file = sender.file(&i.to_string(), &[i]);
        transfers.push(sender.send(&file, &receiver).await);
    }
    receiver.offered(8).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(receiver.transfers().list().len(), 8);
    // This makes room for another one
    let first = receiver.offered(1).await;
    receiver.transfers().answer(first.id, true).unwrap();
    receiver.end_of(first.id).await;
    receiver.offered(9).await;

    // The questions do not get in the way of cancelling them
    for id in transfers {
        let _ = sender.transfers().cancel(id);
    }
    for transfer in &receiver.transfers().list()[1..] {
        let end = receiver.end_of(transfer.id).await.state;
        assert_eq!(end, failed("cancelled by the sender"));
        // Which is final
        assert!(receiver.transfers().answer(transfer.id, true).is_err());
        assert_eq!(receiver.end_of(transfer.id).await.state, end);
    }
    assert_eq!(receiver.downloads().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn both_sides_can_cancel() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let file = sender.file("a.bin", &contents(100 * CHUNK_SIZE));

    // While the receiver is being asked
    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(1).await;
    // The same file can only be sent once at a time
    let again = sender.send(&file, &receiver).await;
    let end = sender.end_of(again).await.state;
    assert_eq!(end, failed("this file is already being sent to that peer"));
    sender.transfers().cancel(id).unwrap();
    assert!(sender.transfers().cancel(id).is_err());
    let end = receiver.end_of(offer.id).await.state;
    assert_eq!(end, failed("cancelled by the sender"));

    // The sender, in the middle of it. What has arrived is kept.
    let started = |transfer: &Transfer| transfer.done > 0;
    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(2).await;
    receiver.transfers().answer(offer.id, true).unwrap();
    receiver.wait_for(offer.id, started).await;
    sender.transfers().cancel(id).unwrap();
    let end = receiver.end_of(offer.id).await.state;
    assert_eq!(end, failed("cancelled by the sender"));
    assert_eq!(sender.end_of(id).await.state, TransferState::Cancelled);
    assert_eq!(receiver.partial_downloads().len(), 1);

    // The receiver, in the middle of it
    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(3).await;
    receiver.transfers().answer(offer.id, true).unwrap();
    receiver.wait_for(offer.id, started).await;
    receiver.transfers().cancel(offer.id).unwrap();
    let end = sender.end_of(id).await.state;
    assert_eq!(end, refused("cancelled by the receiver"));
    let end = receiver.end_of(offer.id).await.state;
    assert_eq!(end, TransferState::Cancelled);
    assert!(receiver.partial_downloads().is_empty());
    assert!(receiver.downloads().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_intact_after_cancelling_it_repeatedly() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(everyone()).await);
    let contents = contents(100 * CHUNK_SIZE);
    let file = sender.file("a.bin", &contents);
    for i in 0..8 {
        let id = sender.send(&file, &receiver).await;
        let offer = receiver.offered(i + 1).await;
        // Further each time, while there are still many chunks on their way
        let enough = (5 * i * CHUNK_SIZE) as u64;
        receiver.wait_for(offer.id, |t| t.done >= enough).await;
        // Either side, without waiting until the other one has noticed
        if i % 2 == 0 {
            sender.transfers().cancel(id).unwrap();
        } else {
            receiver.transfers().cancel(offer.id).unwrap();
            sender.end_of(id).await;
        }
    }
    let id = sender.send(&file, &receiver).await;
    assert_eq!(sender.end_of(id).await.state, TransferState::Done);
    assert!(receiver.partial_downloads().is_empty());
    assert_eq!(receiver.downloads(), ["a.bin"]);
    let received = receiver.offered(9).await.path.unwrap();
    assert!(fs::read(received).unwrap() == contents);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_continues_after_the_receiver_restarts() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(everyone()).await);
    let contents = contents(100 * CHUNK_SIZE);
    let file = sender.file("a.bin", &contents);
    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(1).await;
    let enough = 10 * CHUNK_SIZE as u64;
    let progress = receiver.wait_for(offer.id, |t| t.done >= enough).await;
    assert_eq!(progress.state, TransferState::Active, "too fast");

    let receiver = receiver.restart(everyone()).await;
    let offer = receiver.offered(1).await;
    let active = |transfer: &Transfer| transfer.state != TransferState::Waiting;
    let progress = receiver.wait_for(offer.id, active).await;
    assert!(progress.done >= enough, "started again: {progress:?}");
    assert_eq!(sender.end_of(id).await.state, TransferState::Done);
    let received = receiver.end_of(offer.id).await;
    assert_eq!(received.state, TransferState::Done);
    assert!(fs::read(received.path.unwrap()).unwrap() == contents);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_received_once_if_the_receiver_stops_at_the_end() {
    let sender = Peer::start(ask()).await;
    let mut receiver = Peer::start(everyone()).await;
    let mut expected = Vec::new();
    for i in 0..5 {
        let name = format!("{i}.bin");
        let file = sender.file(&name, &[i; CHUNK_SIZE]);
        expected.push(name);
        let id = sender.send(&file, &receiver).await;
        let offer = receiver.offered(1).await;
        // It is being published now, or was just now
        let complete = |transfer: &Transfer| transfer.done == transfer.size;
        receiver.wait_for(offer.id, complete).await;
        receiver = receiver.restart(everyone()).await;
        assert_eq!(sender.end_of(id).await.state, TransferState::Done);
        assert_eq!(receiver.downloads(), expected);
        // The next file is the first one that this node lists
        receiver = receiver.restart(everyone()).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_transfer_continues_when_the_sender_sends_it_again() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let contents = contents(100 * CHUNK_SIZE);
    let file = sender.file("a.bin", &contents);
    sender.send(&file, &receiver).await;
    let offer = receiver.offered(1).await;
    receiver.transfers().answer(offer.id, true).unwrap();
    receiver.wait_for(offer.id, |t| t.done > 0).await;

    let sender = sender.restart(ask()).await;
    let interrupted = |transfer: &Transfer| transfer.state == TransferState::Interrupted;
    receiver.wait_for(offer.id, interrupted).await;
    // The user has agreed to this already
    let id = sender.send(&file, &receiver).await;
    assert_eq!(sender.end_of(id).await.state, TransferState::Done);
    let received = receiver.end_of(offer.id).await;
    assert_eq!(received.state, TransferState::Done);
    assert!(fs::read(received.path.unwrap()).unwrap() == contents);
    assert_eq!(receiver.transfers().list().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_ends_when_the_sender_goes_away() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let file = sender.file("a.txt", b"hello");
    sender.send(&file, &receiver).await;
    let offer = receiver.offered(1).await;
    drop(sender);
    let end = receiver.end_of(offer.id).await.state;
    assert_eq!(end, failed("the sender went away"));
    assert!(receiver.transfers().answer(offer.id, true).is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_changes_is_not_received() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let file = sender.file("a.txt", b"hello");
    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(1).await;
    fs::write(&file, b"HELLO").unwrap();
    receiver.transfers().answer(offer.id, true).unwrap();
    let reason = "the file has changed";
    assert_eq!(sender.end_of(id).await.state, refused(reason));
    assert_eq!(receiver.end_of(offer.id).await.state, failed(reason));
    assert!(receiver.downloads().is_empty());

    let id = sender.send(&file, &receiver).await;
    let offer = receiver.offered(2).await;
    fs::remove_file(&file).unwrap();
    receiver.transfers().answer(offer.id, true).unwrap();
    let reason = "the sender can no longer read the file";
    assert_eq!(sender.end_of(id).await.state, refused(reason));
}

#[tokio::test(flavor = "multi_thread")]
async fn only_files_can_be_sent() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let deceptive = sender.file("gpj.\u{202e}exe", b"");
    for path in [
        sender.dir.path().to_path_buf(),
        sender.dir.path().join("missing"),
        deceptive,
    ] {
        let result = sender.transfers().send(path, receiver.addr.clone()).await;
        assert!(result.is_err());
    }
    assert!(sender.transfers().list().is_empty());
}

/// A peer that does not follow the rules
struct Attacker {
    network: LibP2pNetworkService,
    /// What it claims to share, whatever it is asked for
    shared: Vec<SharedFile>,
    _dir: TempDir,
}

impl Attacker {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let network = LibP2pNetworkService::new(config(dir.path(), 0));
        let network = network.await.unwrap();
        network.start(0).await.unwrap();
        Self {
            network,
            shared: Vec::new(),
            _dir: dir,
        }
    }

    async fn offer(&self, victim: &Peer, offer: Offer) -> OfferReply {
        let peer = self.network.connect_to_peer(victim.addr.clone()).await;
        let reply = self.network.offer(peer.unwrap(), offer);
        let reply = tokio::time::timeout(TIMEOUT, reply).await;
        reply.expect("no reply").unwrap()
    }

    /// Answer all requests for hashes and chunks with these
    async fn answer_with(&self, hashes: &ChunkHashes, chunk: impl Fn() -> DataReply) {
        let mut requests = self.network.take_requests().unwrap();
        while let Some(request) = requests.recv().await {
            if let IncomingRequest::Data(_, request, channel) = request {
                let reply = match request {
                    DataRequest::Hashes { page, .. } => {
                        DataReply::Data(hashes.page(page as usize).unwrap())
                    }
                    DataRequest::Chunk { .. } => chunk(),
                    DataRequest::Withdraw(_) => DataReply::Withdrawn,
                    DataRequest::Search(_) => DataReply::Files(self.shared.clone()),
                    DataRequest::Folder(_) => {
                        let (listing, size) = (hashes.id(), hashes.size());
                        DataReply::Folder { listing, size }
                    }
                };
                self.network.reply_with_data(channel, reply);
            }
        }
    }
}

/// The hashes and the ID of some contents
fn identify(contents: &[u8]) -> (ChunkHashes, ContentId) {
    let file = tempfile::NamedTempFile::new().unwrap();
    fs::write(file.path(), contents).unwrap();
    let source = SourceFile::new(file.path().into()).unwrap();
    let hashes = source.hash(|_| Ok(())).unwrap();
    let id = hashes.id();
    (hashes, id)
}

#[tokio::test(flavor = "multi_thread")]
async fn malicious_offers_are_refused() {
    let victim = Peer::start(everyone()).await;
    let attacker = Attacker::start().await;
    let (hashes, file) = identify(b"hello");
    let offer = |name: &str, size: u64| Offer {
        id: size.into(),
        file,
        name: name.into(),
        size,
    };

    for name in ["", "..", "../evil", "/tmp/evil", "a\\b", "\x1b[2J"] {
        let reply = attacker.offer(&victim, offer(name, 5)).await;
        assert!(matches!(reply, OfferReply::Refused(_)), "{name:?}");
    }
    let reply = attacker.offer(&victim, offer("a", MAX_FILE_SIZE + 1)).await;
    assert_eq!(reply, OfferReply::Refused("the file is too large".into()));
    assert!(victim.transfers().list().is_empty());

    let chunk = || DataReply::Data(b"HELLO".to_vec());
    let attack = async {
        // These hashes belong to a file with another size
        let reply = attacker.offer(&victim, offer("a", 4)).await;
        let reason = "the sender sent wrong hashes";
        assert_eq!(reply, OfferReply::Refused(reason.into()));
        // And these are right, but the data is not
        let reply = attacker.offer(&victim, offer("a", 5)).await;
        let reason = "the sender sent wrong data";
        assert_eq!(reply, OfferReply::Refused(reason.into()));
    };
    tokio::select! {
        () = attacker.answer_with(&hashes, chunk) => unreachable!(),
        () = attack => {}
    }
    assert!(victim.downloads().is_empty());
    // Nor does anything useless stay
    assert!(victim.partial_downloads().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn shared_files_can_be_found_and_got_without_asking() {
    let nobody = AcceptPolicy::default;
    let (sharer, other) = (Peer::start(nobody()).await, Peer::start(nobody()).await);
    let contents = contents(3 * CHUNK_SIZE + 1);
    let path = sharer.file("Holiday Ünï.bin", &contents);
    let own = sharer.share(path.clone()).await.unwrap();
    let hidden = sharer.file("secret.txt", b"secret");
    let own_id = sharer.id();
    assert_eq!((&own.publisher, own.size), (&own_id, contents.len() as u64));
    assert_eq!(
        sharer.transfers().shared().await.unwrap(),
        slice::from_ref(&own)
    );

    // Not connected yet
    assert!(other.search("", &[]).await.is_empty());
    let found = other.search("ünï", &[&sharer]).await;
    let expected = FoundFile {
        file: own.file.clone(),
        name: own.name.clone(),
        size: own.size,
        publisher: own_id.clone(),
        peers: 1,
    };
    assert_eq!(found, slice::from_ref(&expected));
    // From here on we are
    assert_eq!(other.search("", &[]).await, [expected]);
    assert!(other.search("secret", &[]).await.is_empty());
    let (_, secret) = identify(&fs::read(hidden).unwrap());
    assert!(other.get(&secret.to_hex(), &[&sharer]).await.is_err());

    let id = other.get(&own.file, &[]).await.unwrap();
    let end = other.end_of(id).await;
    assert_eq!(end.state, TransferState::Done);
    assert_eq!((end.peer, end.sources), (own_id, Some(1)));
    assert!(fs::read(end.path.unwrap()).unwrap() == contents);
    // Nobody has asked for that
    assert!(other.transfers().shared().await.unwrap().is_empty());

    // The path is enough
    let path = path.display().to_string();
    assert_eq!(sharer.transfers().unshare(&path).await.unwrap(), own);
    assert!(sharer.transfers().unshare(&path).await.is_err());
    assert!(other.search("", &[]).await.is_empty());
    let error = other.get(&own.file, &[]).await.unwrap_err();
    assert!(error.contains("shares this file"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_shared_once_whatever_its_path_looks_like() {
    let sharer = Peer::start(ask()).await;
    let path = sharer.file("notes.txt", b"old");
    let directory = path.parent().unwrap();
    fs::create_dir(directory.join("other")).unwrap();
    let detour = directory.join("other").join("..").join("notes.txt");
    let transfers = sharer.transfers();

    sharer.share(path.clone()).await.unwrap();
    fs::write(&path, b"new contents").unwrap();
    let new = sharer.share(detour.clone()).await.unwrap();
    assert_eq!(transfers.shared().await.unwrap(), slice::from_ref(&new));

    // Even if it is gone
    fs::remove_file(&path).unwrap();
    let removed = transfers.unshare(&detour.display().to_string()).await;
    assert_eq!(removed.unwrap().file, new.file);
    assert!(transfers.shared().await.unwrap().is_empty());

    // What is listed by a path counts, not where that leads by now
    #[cfg(unix)]
    {
        let other = sharer.file("other.txt", b"other");
        fs::write(&path, b"notes").unwrap();
        let notes = sharer.share(path).await.unwrap();
        let other = sharer.share(other).await.unwrap();
        fs::remove_file(&notes.path).unwrap();
        std::os::unix::fs::symlink(&other.path, &notes.path).unwrap();
        let removed = transfers.unshare(&detour.display().to_string()).await;
        assert_eq!(removed.unwrap().file, notes.file);
        assert_eq!(transfers.shared().await.unwrap(), slice::from_ref(&other));
        // Unless there is nothing else that this can mean
        let removed = transfers.unshare(&notes.path).await.unwrap();
        assert_eq!(removed.file, other.file);
    }
}

/// Where the folders of a peer are in the tests
impl Peer {
    fn folder(&self) -> PathBuf {
        let path = self.dir.path().join("folder");
        fs::create_dir_all(&path).unwrap();
        path
    }

    /// Write to a file in the folder, which has not changed for a while after that
    fn put(&self, path: &str, contents: &[u8]) {
        let path = self.folder().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        // Each time another one
        static AGE: AtomicU64 = AtomicU64::new(1000);
        let age = Duration::from_secs(AGE.fetch_sub(1, Ordering::Relaxed));
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn contents_of(&self, path: &str) -> String {
        fs::read_to_string(self.folder().join(path)).unwrap()
    }

    /// Share the folder with everybody
    async fn share_folder(&self) {
        self.share_folder_with(Access::Everyone).await;
    }

    async fn share_folder_with(&self, access: Access) {
        let path = self.folder();
        let shared = self.transfers().share_folder(path, None, access).await;
        assert_eq!(shared.unwrap().name, "folder");
    }

    async fn sync_with(&self, peer: &Peer) -> Result<Folder, String> {
        let addr = peer.addr.clone();
        let folder = self
            .transfers()
            .sync_folder(addr, "folder".into(), self.folder());
        folder.await.map_err(|e| e.to_string())
    }

    /// Wait until the last folder is like this, which can take several looks at it
    async fn folder_until(&self, wanted: impl Fn(&Folder) -> bool) -> Folder {
        let deadline = std::time::Instant::now() + TIMEOUT;
        loop {
            self.transfers().check_folders();
            tokio::time::sleep(Duration::from_millis(20)).await;
            let folder = self.transfers().folders().pop().unwrap();
            if wanted(&folder) {
                return folder;
            }
            assert!(std::time::Instant::now() < deadline, "{folder:?}");
        }
    }

    /// Wait until a file has these contents, as in the folder of `sharer`
    async fn wait_for_file(&self, sharer: &Peer, path: &str, contents: &str) {
        let path = self.folder().join(path);
        let is_there = |_: &Folder| {
            sharer.transfers().check_folders();
            fs::read(&path).is_ok_and(|found| found == contents.as_bytes())
        };
        self.folder_until(is_there).await;
    }
}

fn is_ready(folder: &Folder) -> bool {
    folder.state == FolderState::Ready
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_folder_follows_it() {
    let (sharer, other) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let error = other.sync_with(&sharer).await.unwrap_err();
    assert!(
        error.contains("does not share a folder named folder"),
        "{error}"
    );
    let large = contents(3 * CHUNK_SIZE + 1);
    sharer.put("large.bin", &large);
    // The same contents twice
    for path in ["a.txt", "sub/ünï/a.txt"] {
        sharer.put(path, b"hello");
    }
    sharer.put("empty", b"");
    sharer.put(".hidden", b"secret");
    sharer.put(".git/config", b"secret");
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        sharer.file("secret", b"secret"),
        sharer.folder().join("link"),
    )
    .unwrap();
    sharer.share_folder().await;
    let shared = sharer.folder_until(is_ready).await;
    assert_eq!((shared.files, shared.skipped), (4, 0));
    assert_eq!(shared.size, large.len() as u64 + 10);

    other.sync_with(&sharer).await.unwrap();
    let copy = other.folder_until(is_ready).await;
    assert_eq!((copy.files, copy.size), (shared.files, shared.size));
    assert_eq!((copy.missing, copy.done, copy.kept), (0, copy.size, 0));
    assert_eq!(copy.peer, Some(sharer.id()));
    assert!(fs::read(other.folder().join("large.bin")).unwrap() == large);
    assert_eq!(other.contents_of("sub/ünï/a.txt"), "hello");
    assert_eq!(files_in(&other.folder()), ["a.txt", "empty", "large.bin"]);

    // New and changed files arrive, but nothing is deleted
    sharer.put("a.txt", b"hello again");
    sharer.put("sub/new.txt", b"new");
    fs::remove_file(sharer.folder().join("empty")).unwrap();
    sharer
        .folder_until(|folder| folder.files == 4 && folder.size > shared.size)
        .await;
    other.wait_for_file(&sharer, "a.txt", "hello again").await;
    other.wait_for_file(&sharer, "sub/new.txt", "new").await;
    let copy = other.folder_until(is_ready).await;
    assert_eq!((copy.files, copy.missing), (4, 0));
    assert_eq!(other.contents_of("empty"), "");
    // Nothing temporary is left
    let partial = other.folder().join(".cipherstream-partial");
    assert_eq!(files_in(&partial), ["lock"]);

    // It ends for both, and all files stay
    for peer in [&sharer, &other] {
        let removed = peer.transfers().remove_folder(peer.folder()).await;
        assert_eq!(removed.unwrap().len(), 1);
        assert!(peer.transfers().remove_folder(peer.folder()).await.is_err());
        assert!(peer.transfers().folders().is_empty());
        assert_eq!(peer.contents_of("a.txt"), "hello again");
    }
    assert!(other.sync_with(&sharer).await.is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn only_those_who_are_allowed_get_what_is_shared() {
    let mut sharer = Peer::start(ask()).await;
    let (first, second) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let only = |peer: &Peer| Access::Only([peer.node.network().local_peer_id()].into());
    let path = sharer.file("secret.txt", b"secret file");
    sharer.put("a.txt", b"secret in a folder");
    let (_, in_folder) = identify(b"secret in a folder");

    // Whatever a peer asks for, and however, this is all that it gets to know
    let assert_only = async |sharer: &Peer, own: &OwnFile, allowed: &Peer, other: &Peer| {
        assert_eq!(allowed.search("secret", &[sharer]).await.len(), 1);
        assert!(other.search("", &[sharer]).await.is_empty());
        assert!(other.get(&own.file, &[sharer]).await.is_err());
        let listing = async |peer: &Peer| {
            let to = sharer.node.network().local_peer_id();
            let request = DataRequest::Folder("folder".into());
            peer.node.network().request_data(to, request).await.unwrap()
        };
        let DataReply::Folder { listing: id, .. } = listing(allowed).await else {
            panic!("the folder is not shared");
        };
        assert_eq!(listing(other).await, DataReply::NotOffered);
        for file in [ContentId::from_hex(&own.file).unwrap(), in_folder, id] {
            let hashes = DataRequest::Hashes { file, page: 0 };
            let (index, received) = (0, 0);
            let chunk = DataRequest::Chunk {
                file,
                index,
                received,
            };
            for request in [hashes, chunk] {
                let to = sharer.node.network().local_peer_id();
                let ask = async |peer: &Peer| {
                    let network = peer.node.network();
                    network.request_data(to, request.clone()).await.unwrap()
                };
                assert!(matches!(ask(allowed).await, DataReply::Data(_)));
                assert_eq!(ask(other).await, DataReply::NotOffered);
            }
        }
    };

    for (allowed, other) in [(&first, &second), (&second, &first)] {
        // The second time this takes it away from the first one
        let share = sharer.transfers().share(path.clone(), only(allowed));
        let own = share.await.unwrap();
        assert_eq!(own.access, only(allowed));
        sharer.share_folder_with(only(allowed)).await;
        sharer.folder_until(is_ready).await;
        assert_only(&sharer, &own, allowed, other).await;
        let folders = sharer.transfers().folders();
        assert_eq!(folders.len(), 1);
        assert_eq!(folders[0].access, Some(only(allowed)));

        sharer = sharer.restart(ask()).await;
        sharer.folder_until(is_ready).await;
        assert_only(&sharer, &own, allowed, other).await;
    }

    let error = first.sync_with(&sharer).await.unwrap_err();
    assert!(error.contains("does not share a folder"), "{error}");
    second.sync_with(&sharer).await.unwrap();
    second.folder_until(is_ready).await;
    assert_eq!(second.contents_of("a.txt"), "secret in a folder");

    // The copy does not get any further changes from then on
    sharer.share_folder_with(only(&first)).await;
    sharer.put("a.txt", b"new");
    let has_ended = |folder: &Folder| match &folder.state {
        FolderState::Failed(error) => error.contains("does not share this folder"),
        _ => false,
    };
    second.folder_until(has_ended).await;
    assert_eq!(second.contents_of("a.txt"), "secret in a folder");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_keeps_what_its_user_has_changed() {
    let (sharer, other) = (Peer::start(ask()).await, Peer::start(ask()).await);
    for path in ["changed", "deleted", "same", "other", "dir", "in/the/way"] {
        sharer.put(path, b"shared");
    }
    // Some of it is there before
    other.put("same", b"shared");
    other.put("other", b"OTHERS");
    other.put("dir/file", b"mine");
    other.put("in/the", b"mine");
    other.put("own", b"mine");
    sharer.share_folder().await;
    sharer.folder_until(is_ready).await;
    other.sync_with(&sharer).await.unwrap();
    let copy = other.folder_until(is_ready).await;
    assert_eq!((copy.files, copy.kept, copy.missing), (6, 3, 0));
    assert_eq!(other.contents_of("other"), "OTHERS");

    // Of the same size, and of another one
    other.put("changed", b"SHARED");
    fs::remove_file(other.folder().join("deleted")).unwrap();
    for path in ["changed", "other", "same"] {
        sharer.put(path, b"shared again");
    }
    other.wait_for_file(&sharer, "same", "shared again").await;
    other.wait_for_file(&sharer, "deleted", "shared").await;
    let copy = other.folder_until(is_ready).await;
    assert_eq!(copy.kept, 4);
    assert_eq!(other.contents_of("changed"), "SHARED");
    assert_eq!(other.contents_of("other"), "OTHERS");
    for path in ["dir/file", "in/the", "own"] {
        assert_eq!(other.contents_of(path), "mine");
    }

    // Until the user moves it away
    fs::remove_file(other.folder().join("changed")).unwrap();
    other
        .wait_for_file(&sharer, "changed", "shared again")
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn folders_go_on_after_a_restart() {
    let (mut sharer, mut other) = (Peer::start(ask()).await, Peer::start(ask()).await);
    sharer.put("a.txt", b"first");
    sharer.put("b.txt", b"first");
    sharer.share_folder().await;
    sharer.folder_until(is_ready).await;
    other.sync_with(&sharer).await.unwrap();
    other.folder_until(is_ready).await;

    // Both change while the nodes do not run
    other = other.restart(ask()).await;
    sharer = sharer.restart(ask()).await;
    sharer.put("a.txt", b"second");
    other.put("b.txt", b"mine");
    sharer.put("b.txt", b"second");
    other.wait_for_file(&sharer, "a.txt", "second").await;
    let copy = other
        .folder_until(|copy| is_ready(copy) && copy.kept == 1)
        .await;
    assert_eq!(copy.peer, Some(sharer.id()));
    assert_eq!(other.contents_of("b.txt"), "mine");

    // A drive that is not connected leaves an empty directory at best
    let elsewhere = other.dir.path().join("elsewhere");
    fs::rename(other.folder(), &elsewhere).unwrap();
    let is_missing = |folder: &Folder| match &folder.state {
        FolderState::Failed(error) => error.contains("not there"),
        _ => false,
    };
    other.folder_until(is_missing).await;
    assert!(files_in(&other.folder()).is_empty());
    fs::remove_dir(other.folder()).unwrap();
    fs::rename(&elsewhere, other.dir.path().join("folder")).unwrap();
    other.folder_until(is_ready).await;

    // A folder that was removed does not come back
    other
        .transfers()
        .remove_folder(other.folder())
        .await
        .unwrap();
    other = other.restart(ask()).await;
    assert!(other.transfers().folders().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_that_was_interrupted_still_gets_updates() {
    let (sharer, mut other) = (Peer::start(ask()).await, Peer::start(ask()).await);
    sharer.put("a.txt", b"first");
    sharer.put("b.txt", b"other");
    sharer.share_folder().await;
    sharer.folder_until(is_ready).await;
    other.sync_with(&sharer).await.unwrap();
    other.folder_until(is_ready).await;

    // It is going to get this version, but does not note that it has got it
    sharer.put("a.txt", b"the second");
    sharer.folder_until(|folder| folder.size == 15).await;
    fs::remove_file(sharer.folder().join("a.txt")).unwrap();
    let has_failed = |folder: &Folder| matches!(folder.state, FolderState::Failed(_));
    other.folder_until(has_failed).await;
    other.put("a.txt", b"the second");
    other = other.restart(ask()).await;

    // By then, it is not in the list for a while
    sharer
        .folder_until(|folder| is_ready(folder) && folder.files == 1)
        .await;
    let copy = other.folder_until(is_ready).await;
    assert_eq!((copy.files, copy.kept), (1, 0));
    other = other.restart(ask()).await;
    sharer.put("a.txt", b"third");
    other.wait_for_file(&sharer, "a.txt", "third").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_can_be_removed_and_shared_at_the_same_time() {
    let mut peer = Peer::start(ask()).await;
    for _ in 0..20 {
        let transfers = peer.transfers();
        let share = || transfers.share_folder(peer.folder(), None, Access::Everyone);
        // One of them may be too early
        let _ = tokio::join!(share(), transfers.remove_folder(peer.folder()), share());
    }
    let folders = peer.transfers().folders().len();
    peer = peer.restart(ask()).await;
    assert_eq!(peer.transfers().folders().len(), folders);
}

#[tokio::test(flavor = "multi_thread")]
#[cfg(unix)]
async fn a_shared_folder_survives_problems_on_the_disk() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let sharer = Peer::start(ask()).await;
    sharer.put("a.txt", b"a");
    sharer.share_folder().await;
    sharer.folder_until(is_ready).await;
    let failed_with = |text: &'static str| {
        move |folder: &Folder| match &folder.state {
            FolderState::Failed(error) => error.contains(text),
            _ => false,
        }
    };

    // A new list that cannot be stored is stored later, even if nothing else changes
    let store = sharer.dir.path().join("folders");
    fs::set_permissions(&store, fs::Permissions::from_mode(0o500)).unwrap();
    sharer.put("b.txt", b"b");
    sharer.folder_until(failed_with("ermission denied")).await;
    // It would be shared again after a restart, so this has not worked either
    let removed = sharer.transfers().remove_folder(sharer.folder()).await;
    assert!(removed.is_err());
    assert_eq!(sharer.transfers().folders().len(), 1);
    fs::set_permissions(&store, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(sharer.folder_until(is_ready).await.files, 2);

    // The drive is gone, and something else is there
    let folder = sharer.folder();
    let elsewhere = sharer.dir.path().join("elsewhere");
    fs::rename(&folder, &elsewhere).unwrap();
    fs::create_dir(&folder).unwrap();
    let gone = sharer.folder_until(failed_with("files are gone")).await;
    assert_eq!(gone.files, 2);
    fs::remove_dir(&folder).unwrap();
    symlink(&elsewhere, &folder).unwrap();
    sharer.folder_until(failed_with("link to another")).await;
    fs::remove_file(&folder).unwrap();
    fs::rename(&elsewhere, &folder).unwrap();
    assert_eq!(sharer.folder_until(is_ready).await.files, 2);
    sharer.transfers().remove_folder(folder).await.unwrap();
    assert!(sharer.transfers().folders().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn two_folders_can_follow_each_other() {
    let (a, b) = (Peer::start(ask()).await, Peer::start(ask()).await);
    a.put("a.txt", b"from a");
    b.put("b.txt", b"from b");
    for peer in [&a, &b] {
        peer.share_folder().await;
        peer.folder_until(is_ready).await;
    }
    a.sync_with(&b).await.unwrap();
    b.sync_with(&a).await.unwrap();
    // Both have to look for what the other one has got
    let both = async |path: &str, contents: &str| {
        tokio::join!(
            a.wait_for_file(&b, path, contents),
            b.wait_for_file(&a, path, contents)
        );
    };
    both("a.txt", "from a").await;
    both("b.txt", "from b").await;
    a.put("a.txt", b"changed by a");
    both("a.txt", "changed by a").await;
    // Once each knows that the other one has the same version. Before that, this
    // would be another file.
    let size = "changed by a".len() + "from b".len();
    let settled = |folder: &Folder| {
        // Each has to go on for the other one
        for peer in [&a, &b] {
            peer.transfers().check_folders();
        }
        folder.done == size as u64 && folder.size == folder.done
    };
    tokio::join!(a.folder_until(settled), b.folder_until(settled));
    b.put("a.txt", b"then by b");
    both("a.txt", "then by b").await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_with_our_secrets_is_not_shared() {
    let peer = Peer::start(ask()).await;
    let share = |path: &Path, name: Option<&str>| {
        let (path, name) = (path.into(), name.map(Into::into));
        let share = peer.transfers().share_folder(path, name, Access::Everyone);
        async { share.await.map_err(|e| e.to_string()) }
    };
    for path in [peer.dir.path(), peer.dir.path().parent().unwrap()] {
        let error = share(path, None).await.unwrap_err();
        assert!(error.contains("which is secret"), "{error}");
    }
    for name in ["folders", "shared"] {
        let error = share(&peer.dir.path().join(name), None).await.unwrap_err();
        assert!(error.contains("its own files"), "{error}");
    }
    assert!(share(&peer.file("a.txt", b""), None).await.is_err());
    assert!(share(&peer.folder(), Some("a/b")).await.is_err());
    share(&peer.folder(), Some("name")).await.unwrap();
    assert!(share(&peer.folder(), Some("other")).await.is_err());
    let other = peer.dir.path().join("other");
    fs::create_dir(&other).unwrap();
    assert!(share(&other, Some("name")).await.is_err());
    assert_eq!(peer.transfers().folders().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_can_be_passed_on_and_come_from_many_peers() {
    let publisher = Peer::start(ask()).await;
    let contents = contents(64 * CHUNK_SIZE);
    let file = publisher.file("a.bin", &contents);
    let file = publisher.share(file).await.unwrap().file;
    let mut sharers = Vec::new();
    for _ in 0..2 {
        let peer = Peer::start(ask()).await;
        let from = vec![publisher.addr.clone()];
        let id = ContentId::from_hex(&file).unwrap();
        let share = Some(Access::Everyone);
        let id = peer.transfers().get_shared(id, from, share).await.unwrap();
        assert_eq!(peer.end_of(id).await.state, TransferState::Done);
        // It is known who it comes from
        let shared = peer.transfers().shared().await.unwrap();
        assert_eq!(shared[0].publisher, publisher.id());
        // They have it already
        assert!(peer.get(&file, &[&publisher]).await.is_err());
        sharers.push(peer);
    }

    let receiver = Peer::start(ask()).await;
    let from = [&publisher, &sharers[0], &sharers[1]];
    let found = receiver.search("a.bin", &from).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].peers, 3);
    let id = receiver.get(&file, &[]).await.unwrap();
    // Once is enough
    let again = receiver.get(&file, &[]).await;
    assert!(again.is_err());
    let is_active = |transfer: &Transfer| {
        let is_partial = transfer.done > 0 && transfer.done < transfer.size;
        is_partial && transfer.state == TransferState::Active && transfer.sources == Some(3)
    };
    receiver.wait_for(id, is_active).await;

    // The others go on if one goes away
    let publisher_id = publisher.id();
    drop(publisher);
    let calm = |transfer: &Transfer| {
        assert_ne!(transfer.state, TransferState::Interrupted);
        transfer.state.has_ended()
    };
    let end = receiver.wait_for(id, calm).await;
    assert_eq!(end.state, TransferState::Done);
    assert_eq!(end.peer, publisher_id);
    assert!(fs::read(end.path.unwrap()).unwrap() == contents);
}

#[tokio::test(flavor = "multi_thread")]
async fn getting_a_file_goes_on_when_a_peer_comes_back() {
    let (mut sharer, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let contents = contents(200 * CHUNK_SIZE);
    let path = sharer.file("a.bin", &contents);
    let own = sharer.share(path.clone()).await.unwrap();
    let id = receiver.get(&own.file, &[&sharer]).await.unwrap();
    receiver.wait_for(id, |transfer| transfer.done > 0).await;
    sharer = sharer.restart(ask()).await;
    // Still shares it
    let shared = sharer.transfers().shared().await.unwrap();
    assert_eq!(shared, slice::from_ref(&own));
    let end = receiver.end_of(id).await;
    assert_eq!(end.state, TransferState::Done);
    assert!(fs::read(end.path.unwrap()).unwrap() == contents);

    // But not if it is not the same file any more
    fs::write(&path, b"changed").unwrap();
    assert!(receiver.search("", &[&sharer]).await.is_empty());
    assert!(!sharer.transfers().shared().await.unwrap()[0].available);
    let new = sharer.share(path).await.unwrap();
    let found = receiver.search("", &[&sharer]).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file, new.file);
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_chunks_do_not_get_in_the_way() {
    let (receiver, sharer) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let contents = contents(20 * CHUNK_SIZE);
    let path = sharer.file("a.bin", &contents);
    let own = sharer.share(path).await.unwrap();

    let mut attacker = Attacker::start().await;
    let (hashes, file) = identify(&contents);
    let key = Keypair::generate_ed25519();
    let details = |name: &str| SharedFile::new(&key, file, name.into(), own.size).unwrap();
    let mut forged = details("b.bin");
    forged.name = "c.bin".into();
    attacker.shared = vec![details("a.bin"), forged, details("not asked for")];
    let addr = address(&attacker.network).await;

    let chunk = || DataReply::Data(vec![0; CHUNK_SIZE]);
    let get = async {
        let query = Query::Name(".bin".into());
        let from = [sharer.addr.clone(), addr];
        let found = receiver.transfers().search(query, &from).await.unwrap();
        // The same contents, but published by two peers
        assert_eq!(found.len(), 2, "{found:?}");
        for found in found {
            assert_eq!((&found.name[..], found.peers), ("a.bin", 2));
        }
        let id = receiver.get(&own.file, &[]).await.unwrap();
        let end = receiver.end_of(id).await;
        assert_eq!((end.state, end.sources), (TransferState::Done, Some(1)));
        assert!(fs::read(end.path.unwrap()).unwrap() == contents);
    };
    tokio::select! {
        () = attacker.answer_with(&hashes, chunk) => unreachable!(),
        () = get => {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn wrong_details_do_not_get_in_the_way() {
    let (receiver, sharer) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let path = sharer.file("a.txt", b"hello");
    let own = sharer.share(path).await.unwrap();

    let mut attacker = Attacker::start().await;
    let (hashes, file) = identify(b"hello");
    let key = Keypair::generate_ed25519();
    // Saying it more often than others does not make it true
    let names = ["b.txt", "c.txt", "d.txt"].map(String::from);
    let details = names.map(|name| SharedFile::new(&key, file, name, 6).unwrap());
    attacker.shared = details.into();
    let from = vec![sharer.addr.clone(), address(&attacker.network).await];

    let chunk = || DataReply::Data(b"hello".to_vec());
    let get = async {
        let share = Some(Access::Everyone);
        let id = receiver.transfers().get_shared(file, from, share).await;
        let end = receiver.end_of(id.unwrap()).await;
        assert_eq!(end.state, TransferState::Done);
        assert_eq!((end.name, end.size, end.peer), (own.name, 5, sharer.id()));
        let shared = receiver.transfers().shared().await.unwrap();
        assert_eq!(shared[0].publisher, sharer.id());
    };
    tokio::select! {
        () = attacker.answer_with(&hashes, chunk) => unreachable!(),
        () = get => {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_peer_is_not_asked_again_while_the_good_one_is_away() {
    let (receiver, sharer) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let contents = contents(200 * CHUNK_SIZE);
    let path = sharer.file("a.bin", &contents);
    let own = sharer.share(path).await.unwrap();

    let mut attacker = Attacker::start().await;
    let (hashes, file) = identify(&contents);
    let key = Keypair::generate_ed25519();
    attacker.shared = vec![SharedFile::new(&key, file, "a.bin".into(), own.size).unwrap()];
    let from = vec![sharer.addr.clone(), address(&attacker.network).await];

    let requested = Cell::new(0);
    let chunk = || {
        requested.set(requested.get() + 1);
        DataReply::Data(vec![0; CHUNK_SIZE])
    };
    let get = async {
        let id = receiver.transfers().get_shared(file, from, None).await;
        let id = id.unwrap();
        // The attacker is known to be bad by now
        let is_known = |transfer: &Transfer| transfer.done > 0 && transfer.sources == Some(1);
        receiver.wait_for(id, is_known).await;
        let before = requested.get();
        let _sharer = sharer.restart(ask()).await;
        let end = receiver.end_of(id).await;
        assert_eq!(end.state, TransferState::Done);
        assert!(fs::read(end.path.unwrap()).unwrap() == contents);
        // Some requests can have been on their way
        assert!(requested.get() <= before.max(4));
    };
    tokio::select! {
        () = attacker.answer_with(&hashes, chunk) => unreachable!(),
        () = get => {}
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_changed_is_not_shared_any_more() {
    let (sharer, other) = (Peer::start(ask()).await, Attacker::start().await);
    let path = sharer.file("a.txt", b"hello");
    sharer.share(path.clone()).await.unwrap();
    let (_, file) = identify(b"hello");
    let peer = other.network.connect_to_peer(sharer.addr.clone()).await;
    let peer = peer.unwrap();
    let requests = [
        DataRequest::Hashes { file, page: 0 },
        DataRequest::Chunk {
            file,
            index: 0,
            received: 0,
        },
    ];
    for request in &requests {
        let reply = other.network.request_data(peer, request.clone()).await;
        assert!(matches!(reply, Ok(DataReply::Data(_))), "{reply:?}");
    }
    // Even if the beginning is the same
    let mut contents = fs::OpenOptions::new().append(true).open(path).unwrap();
    contents.write_all(b", world").unwrap();
    for request in requests {
        let reply = other.network.request_data(peer, request).await;
        assert_eq!(reply.unwrap(), DataReply::NotOffered);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn it_is_an_error_if_a_received_file_cannot_be_shared() {
    let (receiver, sharer) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let path = sharer.file("a.txt", b"hello");
    let own = sharer.share(path).await.unwrap();
    fs::remove_dir(receiver.dir.path().join("shared")).unwrap();
    let file = ContentId::from_hex(&own.file).unwrap();
    let from = vec![sharer.addr.clone()];
    let share = Some(Access::Everyone);
    let id = receiver.transfers().get_shared(file, from, share).await;
    let end = receiver.end_of(id.unwrap()).await;
    let TransferState::Failed(reason) = end.state else {
        panic!("{end:?}");
    };
    assert!(reason.contains("cannot be shared"), "{reason}");
    assert_eq!(fs::read(end.path.unwrap()).unwrap(), b"hello");
}

/// As when the sender is restarted, and the receiver already asks the new node
#[tokio::test(flavor = "multi_thread")]
async fn a_file_that_is_not_offered_any_more_can_still_be_continued() {
    let receiver = Peer::start(everyone()).await;
    let sender = Attacker::start().await;
    let (hashes, file) = identify(b"hello");
    let offer = |id, size| Offer {
        id,
        file,
        name: "a.txt".into(),
        size,
    };
    let is_offered = Cell::new(false);
    let chunk = || {
        if is_offered.get() {
            DataReply::Data(b"hello".to_vec())
        } else {
            DataReply::NotOffered
        }
    };
    let transfer = async {
        let reply = sender.offer(&receiver, offer(1, 5)).await;
        assert_eq!(reply, OfferReply::Interrupted);
        let transfer = receiver.offered(1).await;
        assert_eq!(transfer.state, TransferState::Interrupted);

        // But only as what our user has accepted
        let reply = sender.offer(&receiver, offer(1, 6)).await;
        let reason = "the size of the file is wrong";
        assert_eq!(reply, OfferReply::Refused(reason.into()));

        is_offered.set(true);
        let reply = sender.offer(&receiver, offer(2, 5)).await;
        assert_eq!(reply, OfferReply::Received);
    };
    tokio::select! {
        () = sender.answer_with(&hashes, chunk) => unreachable!(),
        () = transfer => {}
    }
    assert_eq!(receiver.transfers().list().len(), 1);
    assert_eq!(receiver.downloads(), ["a.txt"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_is_given_only_once() {
    let receiver = Peer::start(ask()).await;
    let sender = Attacker::start().await;
    let (hashes, file) = identify(b"hello");
    let offer = |id| Offer {
        id,
        file,
        name: "a.txt".into(),
        size: 5,
    };
    let answer = async |count, accept| {
        let offer = receiver.offered(count).await;
        receiver.transfers().answer(offer.id, accept).unwrap();
    };

    let declined = OfferReply::Refused("declined".into());
    let (reply, ()) = tokio::join!(sender.offer(&receiver, offer(1)), answer(1, false));
    assert_eq!(reply, declined);
    // Insisting does not help
    assert_eq!(sender.offer(&receiver, offer(1)).await, declined);

    let chunk = || DataReply::Data(b"hello".to_vec());
    let received = async {
        let (reply, ()) = tokio::join!(sender.offer(&receiver, offer(2)), answer(2, true));
        assert_eq!(reply, OfferReply::Received);
        // As when the connection was lost before the answer got through
        let reply = sender.offer(&receiver, offer(2)).await;
        assert_eq!(reply, OfferReply::Received);
    };
    tokio::select! {
        () = sender.answer_with(&hashes, chunk) => unreachable!(),
        () = received => {}
    }
    // It is only valid for the same file
    let other = Offer {
        file: identify(b"other").1,
        ..offer(2)
    };
    let reply = sender.offer(&receiver, other).await;
    assert!(matches!(reply, OfferReply::Refused(_)), "{reply:?}");

    // Cancelling can be faster than the offer
    let network = &sender.network;
    let peer = receiver.node.network().local_peer_id();
    let reply = network.request_data(peer, DataRequest::Withdraw(3)).await;
    assert!(matches!(reply, Ok(DataReply::Withdrawn)), "{reply:?}");
    let reply = sender.offer(&receiver, offer(3)).await;
    let reason = "cancelled by the sender";
    assert_eq!(reply, OfferReply::Refused(reason.into()));

    assert_eq!(receiver.transfers().list().len(), 2);
    assert_eq!(receiver.downloads(), ["a.txt"]);

    // Restarting changes none of this
    let last = receiver.offered(2).await.id;
    let receiver = receiver.restart(ask()).await;
    assert_eq!(sender.offer(&receiver, offer(1)).await, declined);
    let reply = sender.offer(&receiver, offer(2)).await;
    assert_eq!(reply, OfferReply::Received);
    assert!(receiver.transfers().list().is_empty());
    assert_eq!(receiver.downloads(), ["a.txt"]);
    // An answer that was meant for an earlier question does not apply to this one
    let question = tokio::select! {
        reply = sender.offer(&receiver, offer(4)) => panic!("{reply:?}"),
        question = receiver.offered(1) => question,
    };
    assert!(question.id > last);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_peer_cannot_ask_too_many_questions() {
    let victim = Peer::start(ask()).await;
    let attacker = Attacker::start().await;
    // More than that are not even let through at the same time, but the
    // questions stay for a moment when the attacker reconnects. So use files
    // that are accepted, and then never sent.
    let answers = async {
        let mut requests = attacker.network.take_requests().unwrap();
        while let Some(request) = requests.recv().await {
            if let IncomingRequest::Data(_, _, channel) = request {
                let network = &attacker.network;
                network.reply_with_data(channel, DataReply::NotOffered);
            }
        }
    };
    let offer = |i: u8| Offer {
        id: i.into(),
        file: identify(&[i]).1,
        name: i.to_string(),
        size: 1,
    };
    let attack = async {
        for i in 0..16 {
            let accept = async {
                let question = victim.offered(i as usize + 1).await;
                victim.transfers().answer(question.id, true).unwrap();
            };
            let (reply, ()) = tokio::join!(attacker.offer(&victim, offer(i)), accept);
            assert_eq!(reply, OfferReply::Interrupted);
        }
        attacker.offer(&victim, offer(16)).await
    };
    let reply = tokio::select! {
        () = answers => unreachable!(),
        reply = attack => reply,
    };
    let reason = "the receiver is waiting for too many files";
    assert_eq!(reply, OfferReply::Refused(reason.into()));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_are_only_given_to_the_peer_they_are_for() {
    let (sender, receiver) = (Peer::start(ask()).await, Peer::start(ask()).await);
    let path = sender.file("a.txt", b"secret");
    sender.send(&path, &receiver).await;
    receiver.offered(1).await;

    let attacker = Attacker::start().await;
    let peer = attacker.network.connect_to_peer(sender.addr.clone()).await;
    let peer = peer.unwrap();
    let (_, file) = identify(b"secret");
    for request in [
        DataRequest::Hashes { file, page: 0 },
        DataRequest::Chunk {
            file,
            index: 0,
            received: 0,
        },
    ] {
        let reply = attacker.network.request_data(peer, request.clone()).await;
        assert!(matches!(reply, Ok(DataReply::NotOffered)), "{reply:?}");

        // Whom it is for gets it, but nothing beyond its end
        let network = receiver.node.network();
        let reply = network.request_data(peer, request).await;
        assert!(matches!(reply, Ok(DataReply::Data(_))), "{reply:?}");
        let beyond = DataRequest::Chunk {
            file,
            index: 1,
            received: 0,
        };
        let reply = network.request_data(peer, beyond).await;
        assert!(matches!(reply, Ok(DataReply::Refused(_))), "{reply:?}");
    }

    // What the file contains by now was never offered to anybody
    fs::write(path, b"SECRET").unwrap();
    let chunk = DataRequest::Chunk {
        file,
        index: 0,
        received: 0,
    };
    let reply = receiver.node.network().request_data(peer, chunk).await;
    assert!(matches!(reply, Ok(DataReply::Refused(_))), "{reply:?}");
}
