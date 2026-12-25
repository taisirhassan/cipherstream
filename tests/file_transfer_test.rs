//! Transfers files between real nodes in this process.

use cipherstream::{
    AppConfig, InMemoryEventPublisher, LibP2pNetworkService,
    file_transfer::{
        AcceptPolicy, ContentId, DataReply, DataRequest, Direction, Offer, OfferReply, Transfer,
        TransferState, Transfers,
        files::{ChunkHashes, SourceFile},
        types::{CHUNK_SIZE, MAX_FILE_SIZE},
    },
    infrastructure::{data_dir::DataDir, network::IncomingRequest},
    node::Node,
};
use libp2p::{Multiaddr, multiaddr::Protocol};
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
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
    config.network.bootstrap_peers.clear();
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
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let config = config(dir.path(), port);
        let node = Node::start(config, publisher, data_dir.unwrap(), policy);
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
            if let Some(addr) = network.status().await.unwrap().addresses.first() {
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
    _dir: TempDir,
}

impl Attacker {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let network = LibP2pNetworkService::new(config(dir.path(), 0), publisher);
        let network = network.await.unwrap();
        network.start(0).await.unwrap();
        Self { network, _dir: dir }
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
