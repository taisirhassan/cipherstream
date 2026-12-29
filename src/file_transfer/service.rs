//! Sends and receives files.
//!
//! The sender offers a file and keeps offering it when the connection is lost.
//! The receiver decides, fetches the chunks it does not have yet, and verifies
//! them. See [`super::types`] for the messages.
//!
//! Each file that is being received has one task, from the first offer until the
//! transfer has ended. Everything that happens to it is an [`Event`] for that
//! task, so nothing else touches the file.
//!
//! The same goes for files that our user has asked for. Those come from all peers
//! that share them, see [`sharing`]. Whole folders are not among the transfers, see
//! [`syncing`].

pub mod sharing;
pub mod syncing;

use self::sharing::Wanted;
use self::syncing::Folders;
use super::fetch::{Chunks, FetchError, Sources};
use super::files::{ChunkHashes, Downloads, PartialFile, SourceFile, check_name, printable};
use super::folders::FolderStore;
use super::history::History;
use super::index::Index;
use super::types::{ContentId, DataReply, DataRequest, MAX_FILE_SIZE, Offer, OfferId, OfferReply};
use crate::core::traits::DomainResult;
use crate::infrastructure::data_dir::DataDir;
use crate::infrastructure::network::{IncomingRequest, LibP2pNetworkService, RequestError};
use futures::future::Either;
use libp2p::{Multiaddr, PeerId, request_response::ResponseChannel};
use serde::{Deserialize, Serialize, Serializer};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use tracing::info;

/// How many files are offered to a peer at a time. The others wait.
pub(crate) const MAX_OFFERS: usize = 8;

/// How many files are downloaded at a time. The others wait. One peer cannot
/// keep all others waiting.
pub(crate) const MAX_DOWNLOADS: usize = 8;
const MAX_DOWNLOADS_PER_PEER: usize = 4;

/// How many files may be on their way to us, including those that wait for the
/// user. A peer that is restarted can offer new ones while we still expect it to
/// continue the old ones.
const MAX_INCOMING: usize = 128;
const MAX_INCOMING_PER_PEER: usize = 2 * MAX_OFFERS;

/// How often to look for files that nobody is going to continue
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// How many cancelled offers to remember
const MAX_WITHDRAWN: usize = 128;

/// What a sender gets to know about problems on our side
const STORAGE_FAILED: &str = "the receiver could not store the file";

/// When a transfer starts, the oldest ones that have ended are forgotten, so that
/// there are no more than this together with the new one
const MAX_ENDED: usize = 100;

/// How long to keep trying to send or get a file without getting any further
const RETRY_FOR: Duration = Duration::from_secs(5 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);
const TOO_LONG: &str = "no data arrived for too long";

/// How long a sender has to come back after an interruption. This is longer than
/// it tries to.
const WAIT_FOR_SENDER: Duration = Duration::from_secs(15 * 60);

/// Which files to receive
#[derive(Debug, Clone, Default)]
pub struct AcceptPolicy {
    /// Accept everything from anybody
    pub everyone: bool,
    /// Accept everything from these peers
    pub peers: HashSet<PeerId>,
    /// Let the user decide about the rest. Otherwise it is refused, unless there is
    /// an [`Attendant`].
    pub ask: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Sending,
    Receiving,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferState {
    /// Hashing the file to send, once it is its turn
    Preparing,
    /// Our user has to accept or refuse the file
    Asking,
    /// For the receiver to accept the file, or for other transfers to end
    Waiting,
    Active,
    /// Continues once there is a connection again
    Interrupted,
    Done,
    /// The receiver did not want the file
    Refused(String),
    Failed(String),
    Cancelled,
}

impl TransferState {
    pub fn has_ended(&self) -> bool {
        matches!(
            self,
            Self::Done | Self::Refused(_) | Self::Failed(_) | Self::Cancelled
        )
    }
}

/// A file that is, or was, sent or received
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
    pub id: u64,
    pub direction: Direction,
    /// Who sends or receives the file, or who has published it if our user has
    /// asked for it
    pub peer: String,
    /// How many peers we get the file from, if our user has asked for it
    pub sources: Option<usize>,
    pub name: String,
    pub size: u64,
    /// How many bytes have been transferred, or hashed while preparing
    pub done: u64,
    pub state: TransferState,
    /// Where the file is. If we receive it, only known at the end.
    #[serde(serialize_with = "serialize_lossy")]
    pub path: Option<PathBuf>,
}

/// Paths are only for users to read. One that is not valid Unicode must not be a
/// reason to show nothing at all, which is what serde does about it.
fn serialize_lossy<S: Serializer>(path: &Option<PathBuf>, to: S) -> Result<S::Ok, S::Error> {
    path.as_ref()
        .map(|path| path.to_string_lossy())
        .serialize(to)
}

/// The transfers of a node, which end when this is dropped
pub struct Transfers {
    shared: Arc<Shared>,
    requests: AbortHandle,
}

struct Shared {
    network: Arc<LibP2pNetworkService>,
    data_dir: Arc<DataDir>,
    downloads: Arc<Downloads>,
    index: Arc<Index>,
    folders: Folders,
    policy: AcceptPolicy,
    entries: Mutex<Entries>,
    changed: watch::Sender<()>,
}

struct Entries {
    history: History,
    by_id: BTreeMap<u64, Entry>,
    /// The most recent offers that their senders have cancelled. The offer can
    /// arrive after that.
    withdrawn: VecDeque<(PeerId, OfferId)>,
    /// How many [`Attendant`]s there are
    attendants: usize,
    /// The service was dropped, so nothing may be started any more
    closed: bool,
}

struct Entry {
    transfer: Transfer,
    /// Who sends or receives the file. This is us if our user has asked for it.
    peer: PeerId,
    /// Chosen by the sender. If our user has asked for the file, there is no offer,
    /// and this means nothing.
    offer_id: OfferId,
    /// Unknown until a file to send has been hashed
    file: Option<ContentId>,
    /// Takes up one of the places that are limited, see [`Shared::take_slot`]
    has_slot: bool,
    /// A file that the peer may request from us
    source: Option<Arc<(SourceFile, ChunkHashes)>>,
    /// When the peer began to request it, after we have offered it
    requested: Option<Instant>,
    /// Goes to the task that receives the file, for as long as there is one
    events: Option<mpsc::UnboundedSender<Event>>,
    /// The file is complete, so it is too late to cancel
    finishing: bool,
    /// Why we do not receive the file any more, unless that ended by itself
    stopped: Option<Stop>,
    task: Option<AbortHandle>,
}

/// Something that happens to a file while it is being received
enum Event {
    /// Our user wants the file
    Accepted,
    /// Whoever did this has set the state already
    Stopped(Stop),
    /// The sender has lost the connection, and offers the file again
    Offered(ResponseChannel<OfferReply>),
}

#[derive(Clone, Copy, PartialEq)]
enum Stop {
    /// Our user does not want the file
    Declined,
    /// Our user has not answered, and nobody waits for that any more
    Unanswered,
    /// By our user, while receiving the file
    Cancelled,
    /// By the sender
    Withdrawn,
}

impl Stop {
    /// What to tell the sender
    fn reason(self) -> &'static str {
        match self {
            Self::Declined => "declined",
            Self::Cancelled => "cancelled by the receiver",
            Self::Withdrawn => "cancelled by the sender",
            Self::Unanswered => "the sender went away",
        }
    }

    fn reply(self) -> OfferReply {
        match self {
            // We can ask again if the sender comes back
            Self::Unanswered => OfferReply::Interrupted,
            _ => OfferReply::Refused(self.reason().into()),
        }
    }
}

/// Why a file was not received
enum Failure {
    /// See [`Event::Stopped`]
    Stopped(Stop),
    /// See [`Event::Offered`]
    Offered(ResponseChannel<OfferReply>),
    /// The sender went away. It can be continued later.
    Interrupted(String),
    /// The data is not usable
    Failed(String),
    /// A problem on our side, which is none of the sender's business
    Storage(io::Error),
}

impl From<FetchError> for Failure {
    fn from(error: FetchError) -> Self {
        match error {
            FetchError::Interrupted(error) => Self::Interrupted(error),
            FetchError::Failed(error) => Self::Failed(error),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Storage(error)
    }
}

/// What the task that receives a file works with
struct Incoming {
    id: u64,
    /// Those that have the file. For an offer, that is the one who has made it.
    peers: Vec<PeerId>,
    offer: Offer,
    /// Where the sender waits for the outcome, unless it has got one
    channel: Option<ResponseChannel<OfferReply>>,
    /// Set if our user has asked for the file, so that nobody has offered it
    wanted: Option<Wanted>,
    events: Events,
}

struct Events(mpsc::UnboundedReceiver<Event>);

impl Events {
    /// Wait for something, unless an event ends this. Never use this for work
    /// that changes files, as it could not be waited for any more.
    async fn or<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Failure> {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                biased;
                Some(event) = self.0.recv() => Self::check(event)?,
                result = &mut work => return Ok(result),
            }
        }
    }

    /// Fail if there was an event that ends the work
    fn check_all(&mut self) -> Result<(), Failure> {
        while let Ok(event) = self.0.try_recv() {
            Self::check(event)?;
        }
        Ok(())
    }

    fn check(event: Event) -> Result<(), Failure> {
        match event {
            Event::Accepted => Ok(()),
            Event::Stopped(stop) => Err(Failure::Stopped(stop)),
            Event::Offered(channel) => Err(Failure::Offered(channel)),
        }
    }
}

/// One of the places that [`Shared::take_slot`] hands out, until this is dropped
struct Slot {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(entry) = self.shared.entries().by_id.get_mut(&self.id) {
            entry.has_slot = false;
        }
        self.shared.notify();
    }
}

/// Somebody who can be asked about files until this is dropped, see
/// [`Transfers::attend`]
pub struct Attendant(Arc<Shared>);

impl Drop for Attendant {
    fn drop(&mut self) {
        self.0.entries().attendants -= 1;
    }
}

/// Decides when to try again to send or get a file, and when to give up
#[derive(Default)]
struct Retries {
    /// How far we, or the receiver, have got
    done: u64,
    /// How often, and for how long, we have tried without getting any further
    failures: u32,
    wasted: Duration,
}

impl Retries {
    /// How long to wait after an attempt that took up some time without success
    fn next(&mut self, done: u64, wasted: Duration) -> Option<Duration> {
        if done > self.done {
            self.advance(done);
        } else {
            self.wasted += wasted;
        }
        if self.wasted > RETRY_FOR {
            return None;
        }
        let delay = FIRST_RETRY * 2_u32.saturating_pow(self.failures);
        let delay = delay.min(MAX_RETRY_DELAY);
        self.failures += 1;
        self.wasted += delay;
        Some(delay)
    }

    /// Something has arrived, so all that was wasted before does not count any more
    fn advance(&mut self, done: u64) {
        *self = Self {
            done,
            ..Self::default()
        };
    }

    /// How long the next attempt can take without getting any further. The last one
    /// gets some time as well.
    fn remaining(&self) -> Duration {
        RETRY_FOR.saturating_sub(self.wasted).max(MAX_RETRY_DELAY)
    }
}

impl Transfers {
    /// Handle the file transfers of `network`, storing received files in
    /// `download_dir`, and what has to be remembered in `data_dir`
    pub async fn start(
        network: Arc<LibP2pNetworkService>,
        data_dir: Arc<DataDir>,
        download_dir: PathBuf,
        policy: AcceptPolicy,
    ) -> DomainResult<Self> {
        let downloads = open_downloads(download_dir).await?;
        let dir = data_dir.clone();
        let history = blocking(move || History::open(dir))
            .await
            .map_err(|e| format!("Failed to read the earlier transfers: {e}"))?;
        let dir = data_dir.clone();
        let index = blocking(move || Index::open(dir))
            .await
            .map_err(|e| format!("Failed to read which files are shared: {e}"))?;
        let dir = data_dir.clone();
        let (store, folders) = blocking(move || FolderStore::open(dir))
            .await
            .map_err(|e| format!("Failed to read which folders there are: {e}"))?;
        // Last, as this cannot be done again if something else fails
        let requests = network
            .take_requests()
            .ok_or("Something else handles the file transfers already")?;
        let shared = Arc::new(Shared {
            network,
            data_dir,
            downloads,
            index: Arc::new(index),
            folders: Folders::new(store),
            policy,
            entries: Mutex::new(Entries::new(history)),
            changed: watch::Sender::new(()),
        });
        shared.restore_folders(folders);
        let requests = tokio::spawn(shared.clone().handle_requests(requests));
        Ok(Self {
            shared,
            requests: requests.abort_handle(),
        })
    }

    /// Start sending a file to a peer, given as an address or `/p2p/<peer ID>`.
    /// Returns the ID of the transfer once there is a connection.
    ///
    /// If this is dropped before that, the file is not sent.
    pub async fn send(&self, path: PathBuf, addr: Multiaddr) -> DomainResult<u64> {
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name
            .ok_or("The file name is not valid Unicode")?
            .to_string();
        check_name(&name).map_err(|e| format!("Cannot send {}: {e}", printable(&name)))?;
        let source = blocking(move || SourceFile::new(path)).await;
        let source = source.map_err(|e| format!("Cannot send {name}: {e}"))?;

        let peer = self.shared.network.connect_to_peer(addr.clone()).await?;
        // To find the same peer again if the connection is lost
        let addr = addr
            .with_p2p(peer)
            .map_err(|addr| format!("{addr} does not belong to {peer}"))?;

        let transfer = Transfer {
            id: 0,
            direction: Direction::Sending,
            peer: peer.to_string(),
            sources: None,
            name,
            size: source.size(),
            done: 0,
            state: TransferState::Preparing,
            path: Some(source.path().into()),
        };
        let mut entries = self.shared.entries();
        let id = entries
            .add(transfer, peer, uuid::Uuid::new_v4().as_u128())
            .map_err(|e| format!("Failed to store the transfer: {e}"))?;
        entries.spawn(id, self.shared.clone().send(id, source, peer, addr));
        drop(entries);
        self.shared.notify();
        Ok(id)
    }

    /// All transfers, the oldest one first
    pub fn list(&self) -> Vec<Transfer> {
        let entries = self.shared.entries();
        entries.by_id.values().map(|e| e.transfer.clone()).collect()
    }

    pub fn get(&self, id: u64) -> Option<Transfer> {
        let entries = self.shared.entries();
        entries.by_id.get(&id).map(|e| e.transfer.clone())
    }

    /// Is notified whenever a transfer changes
    pub fn changes(&self) -> watch::Receiver<()> {
        self.shared.changed.subscribe()
    }

    /// Ask about files even if the policy is to refuse them, as somebody is looking
    /// at the transfers. Questions that are open when that ends stay open.
    pub fn attend(&self) -> Attendant {
        self.shared.entries().attendants += 1;
        Attendant(self.shared.clone())
    }

    /// Accept or refuse a file that we are asked about
    pub fn answer(&self, id: u64, accept: bool) -> DomainResult<()> {
        let mut entries = self.shared.entries();
        let entry = entries.get(id)?;
        if entry.transfer.state != TransferState::Asking {
            return Err(format!("Transfer {id} is not waiting for an answer").into());
        }
        if accept {
            entry.transfer.state = TransferState::Waiting;
            entry.send(Event::Accepted);
        } else {
            let state = TransferState::Refused(Stop::Declined.reason().into());
            entries.stop(id, state, Stop::Declined);
        }
        drop(entries);
        self.shared.notify();
        Ok(())
    }

    /// End a transfer
    pub fn cancel(&self, id: u64) -> DomainResult<()> {
        let mut entries = self.shared.entries();
        let entry = entries.get(id)?;
        if entry.finishing || entry.transfer.state.has_ended() {
            return Err(format!("Transfer {id} has already ended").into());
        }
        match entry.transfer.direction {
            Direction::Sending => {
                entry.transfer.state = TransferState::Cancelled;
                if let Some(task) = entry.task.take() {
                    task.abort();
                }
                // Otherwise the receiver does not know about it yet
                if entry.source.take().is_some() {
                    let (network, peer) = (self.shared.network.clone(), entry.peer);
                    let request = DataRequest::Withdraw(entry.offer_id);
                    entries.spawn(id, async move {
                        // It can be lost, or the receiver can be too busy
                        for seconds in [1, 2, 4, 8, 16] {
                            let reply = network.request_data(peer, request.clone()).await;
                            let Err(RequestError::Lost(_)) = reply else {
                                return;
                            };
                            tokio::time::sleep(Duration::from_secs(seconds)).await;
                        }
                    });
                }
            }
            Direction::Receiving => {
                let stop = if entry.transfer.state == TransferState::Asking {
                    Stop::Declined
                } else {
                    Stop::Cancelled
                };
                entries.stop(id, TransferState::Cancelled, stop);
            }
        }
        drop(entries);
        self.shared.notify();
        Ok(())
    }
}

impl Drop for Transfers {
    fn drop(&mut self) {
        self.requests.abort();
        self.shared.folders.close();
        let mut entries = self.shared.entries();
        entries.closed = true;
        for entry in entries.by_id.values() {
            if let Some(task) = &entry.task {
                task.abort();
            }
        }
    }
}

impl Entries {
    fn new(history: History) -> Self {
        Self {
            history,
            by_id: BTreeMap::new(),
            withdrawn: VecDeque::new(),
            attendants: 0,
            closed: false,
        }
    }

    fn add(&mut self, mut transfer: Transfer, peer: PeerId, offer_id: OfferId) -> io::Result<u64> {
        let id = self.history.next_id()?;
        transfer.id = id;
        // Those with a task may still have to clean up
        let ended = |entry: &Entry| entry.transfer.state.has_ended() && !entry.is_receiving();
        let count = self.by_id.values().filter(|entry| ended(entry)).count();
        // The oldest ones, and room for this one
        let mut excess = (count + 1).saturating_sub(MAX_ENDED);
        self.by_id.retain(|_, entry| {
            let remove = excess > 0 && ended(entry);
            excess -= usize::from(remove);
            !remove
        });

        let entry = Entry {
            transfer,
            peer,
            offer_id,
            file: None,
            has_slot: false,
            source: None,
            requested: None,
            events: None,
            finishing: false,
            stopped: None,
            task: None,
        };
        self.by_id.insert(id, entry);
        Ok(id)
    }

    fn get(&mut self, id: u64) -> DomainResult<&mut Entry> {
        let entry = self.by_id.get_mut(&id);
        Ok(entry.ok_or_else(|| format!("There is no transfer {id}"))?)
    }

    /// Files that we are sending to a peer
    fn sending(&mut self, peer: PeerId, file: ContentId) -> impl Iterator<Item = &mut Entry> {
        self.by_id.values_mut().filter(move |entry| {
            entry.peer == peer
                && entry.file == Some(file)
                && entry.transfer.direction == Direction::Sending
                && !entry.transfer.state.has_ended()
        })
    }

    /// What a peer has offered to us with this ID
    fn offered(&mut self, peer: PeerId, offer_id: OfferId) -> Option<&mut Entry> {
        // The most recent one, if this was given up and tried again
        self.by_id.values_mut().rev().find(|entry| {
            entry.peer == peer
                && entry.offer_id == offer_id
                && entry.transfer.direction == Direction::Receiving
        })
    }

    fn spawn(&mut self, id: u64, task: impl Future<Output = ()> + Send + 'static) {
        if !self.closed
            && let Some(entry) = self.by_id.get_mut(&id)
        {
            entry.task = Some(tokio::spawn(task).abort_handle());
        }
    }

    /// Stop receiving a file. This is final, even if the node is stopped before the
    /// task that receives the file gets to know about it.
    fn stop(&mut self, id: u64, state: TransferState, stop: Stop) {
        if let Some(entry) = self.by_id.get_mut(&id) {
            entry.transfer.state = state;
            entry.stopped = Some(stop);
            entry.send(Event::Stopped(stop));
        }
        self.record(id, &stop.reply());
    }

    /// The task that receives a file has ended. Returns what to tell the sender, and
    /// whether this was stopped. That counts even if something else went wrong
    /// before the task got to know about it.
    fn end(
        &mut self,
        id: u64,
        state: TransferState,
        reply: OfferReply,
    ) -> (OfferReply, Option<Stop>) {
        let mut stopped = None;
        if let Some(entry) = self.by_id.get_mut(&id) {
            stopped = entry.stopped;
            if stopped.is_none() {
                entry.transfer.state = state;
            }
        }
        let reply = stopped.map_or(reply, Stop::reply);
        self.record(id, &reply);
        (reply, stopped)
    }

    /// Remember what we answer to the most recent offer of a file, unless there is
    /// an answer already
    fn record(&mut self, id: u64, reply: &OfferReply) {
        if let Some(entry) = self.by_id.get(&id)
            && let Some(file) = entry.file
            // Otherwise nobody has offered it
            && entry.transfer.sources.is_none()
            // This is no answer, as the file can be offered again
            && *reply != OfferReply::Interrupted
        {
            let offer = Offer {
                id: entry.offer_id,
                file,
                name: entry.transfer.name.clone(),
                size: entry.transfer.size,
            };
            self.history.record(entry.peer, &offer, reply.clone());
        }
    }
}

impl Entry {
    /// Whether there is a task that receives this file
    fn is_receiving(&self) -> bool {
        self.events
            .as_ref()
            .is_some_and(|events| !events.is_closed())
    }

    fn send(&self, event: Event) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    /// We are about to offer the file
    fn start_offer(&mut self) {
        self.transfer.state = TransferState::Waiting;
        self.requested = None;
    }

    /// The peer has requested some of the file
    fn requested(&mut self) {
        self.requested.get_or_insert_with(Instant::now);
        self.transfer.state = TransferState::Active;
    }

    /// The offer has failed. Returns for how long the peer has tried to get the
    /// file, without the time that it took to decide.
    fn interrupted(&mut self) -> Duration {
        self.transfer.state = TransferState::Interrupted;
        let requested = self.requested.take();
        requested.map_or(Duration::ZERO, |requested| requested.elapsed())
    }
}

impl Shared {
    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap()
    }

    fn notify(&self) {
        self.changed.send_replace(());
    }

    /// Change a transfer. Returns false if it has ended.
    fn update(&self, id: u64, change: impl FnOnce(&mut Transfer)) -> bool {
        self.update_entry(id, |entry| change(&mut entry.transfer))
    }

    fn update_entry(&self, id: u64, change: impl FnOnce(&mut Entry)) -> bool {
        let mut entries = self.entries();
        if entries.closed {
            return false;
        }
        let Some(entry) = entries.by_id.get_mut(&id) else {
            return false;
        };
        if entry.transfer.state.has_ended() {
            return false;
        }
        change(entry);
        drop(entries);
        self.notify();
        true
    }

    fn set_state(&self, id: u64, state: TransferState) -> bool {
        self.update(id, |transfer| transfer.state = state)
    }

    /// Reports the progress of work that blocks, and ends that along with the
    /// transfer. It does not keep the network running until then.
    fn progress(self: &Arc<Self>, id: u64) -> impl FnMut(u64) -> io::Result<()> + use<> {
        let shared = Arc::downgrade(self);
        move |done| {
            let shared = shared.upgrade();
            if shared.is_some_and(|s| s.update(id, |transfer| transfer.done = done)) {
                Ok(())
            } else {
                Err(io::Error::other("the transfer has ended"))
            }
        }
    }

    /// Wait until few enough transfers are under way to start another one
    async fn take_slot(self: &Arc<Self>, id: u64) -> Slot {
        let mut changes = self.changed.subscribe();
        loop {
            changes.borrow_and_update();
            if self.try_take_slot(id) {
                let shared = self.clone();
                return Slot { shared, id };
            }
            // Cannot fail, as we have the sender
            let _ = changes.changed().await;
        }
    }

    fn try_take_slot(&self, id: u64) -> bool {
        let mut entries = self.entries();
        let Some(entry) = entries.by_id.get(&id) else {
            return false;
        };
        let (peer, direction) = (entry.peer, entry.transfer.direction);
        let same = |e: &&Entry| e.has_slot && e.transfer.direction == direction;
        let taken: Vec<_> = entries.by_id.values().filter(same).collect();
        let by_peer = taken.iter().filter(|entry| entry.peer == peer).count();
        let is_free = match direction {
            Direction::Sending => by_peer < MAX_OFFERS,
            Direction::Receiving => taken.len() < MAX_DOWNLOADS && by_peer < MAX_DOWNLOADS_PER_PEER,
        };
        if is_free && let Some(entry) = entries.by_id.get_mut(&id) {
            entry.has_slot = true;
        }
        is_free
    }

    // Sending

    async fn send(self: Arc<Self>, id: u64, source: SourceFile, peer: PeerId, addr: Multiaddr) {
        let state = match self.try_send(id, source, peer, addr).await {
            Ok(()) => TransferState::Done,
            Err(state) => state,
        };
        if let Some(entry) = self.entries().by_id.get_mut(&id) {
            entry.source = None;
        }
        self.update(id, |transfer| {
            if state == TransferState::Done {
                transfer.done = transfer.size;
            }
            info!("Sending {} has ended: {state:?}", transfer.name);
            transfer.state = state;
        });
    }

    async fn try_send(
        self: &Arc<Self>,
        id: u64,
        source: SourceFile,
        peer: PeerId,
        addr: Multiaddr,
    ) -> Result<(), TransferState> {
        // Before hashing, so that the hashes of those that wait take up no memory
        let _slot = self.take_slot(id).await;
        let progress = self.progress(id);
        let source = blocking(move || {
            let hashes = source.hash(progress)?;
            Ok((source, hashes))
        });
        let source = source
            .await
            .map_err(|e| TransferState::Failed(format!("Failed to read the file: {e}")))?;
        self.update(id, |transfer| {
            transfer.done = 0;
            transfer.state = TransferState::Waiting;
        });
        let offer = self
            .publish(id, peer, source)
            .map_err(TransferState::Failed)?;

        let mut retries = Retries::default();
        loop {
            let start = Instant::now();
            let connection = self.network.connect_to_peer(addr.clone()).await;
            let connecting = start.elapsed();
            let error = match connection {
                Err(e) => e.to_string(),
                Ok(_) => {
                    self.update_entry(id, Entry::start_offer);
                    match self.network.offer(peer, offer.clone()).await {
                        Ok(OfferReply::Received) => return Ok(()),
                        Ok(OfferReply::Refused(reason)) => {
                            return Err(TransferState::Refused(printable(&reason)));
                        }
                        Err(e @ RequestError::Unsupported) => {
                            return Err(TransferState::Failed(e.to_string()));
                        }
                        Ok(OfferReply::Interrupted) => "the receiver could not continue".into(),
                        Err(RequestError::Lost(error)) => error,
                    }
                }
            };

            let mut done = 0;
            let mut wasted = connecting;
            self.update_entry(id, |entry| {
                done = entry.transfer.done;
                wasted += entry.interrupted();
            });
            let Some(delay) = retries.next(done, wasted) else {
                let error = format!("{error}. To continue, send the file again");
                return Err(TransferState::Failed(error));
            };
            info!("Transfer {id} was interrupted, trying again in {delay:?}: {error}");
            tokio::time::sleep(delay).await;
        }
    }

    /// Allow the receiver to request the file
    fn publish(
        &self,
        id: u64,
        peer: PeerId,
        source: (SourceFile, ChunkHashes),
    ) -> Result<Offer, String> {
        let file = source.1.id();
        let mut entries = self.entries();
        if entries.sending(peer, file).next().is_some() {
            return Err("this file is already being sent to that peer".into());
        }
        let entry = entries.get(id).map_err(|e| e.to_string())?;
        // We are being aborted, but still got this far
        if entry.transfer.state.has_ended() {
            return Err("cancelled".into());
        }
        entry.file = Some(file);
        entry.source = Some(Arc::new(source));
        Ok(Offer {
            id: entry.offer_id,
            file,
            name: entry.transfer.name.clone(),
            size: entry.transfer.size,
        })
    }

    async fn handle_requests(self: Arc<Self>, mut requests: mpsc::Receiver<IncomingRequest>) {
        // Dropping this ends the tasks in it. The network limits their number.
        let mut tasks = JoinSet::new();
        let mut cleanup = tokio::time::interval(CLEANUP_INTERVAL);
        // It was done just now
        cleanup.reset();
        loop {
            let request = tokio::select! {
                request = requests.recv() => request,
                _ = cleanup.tick() => {
                    let downloads = self.downloads.clone();
                    tokio::task::spawn_blocking(move || downloads.discard_abandoned());
                    continue;
                }
            };
            let Some(request) = request else { return };
            while tasks.try_join_next().is_some() {}
            match request {
                IncomingRequest::Offer(peer, offer, channel) => {
                    if let Err((channel, reply)) = self.receive_offer(peer, offer, channel) {
                        self.network.reply_to_offer(channel, reply);
                    }
                }
                IncomingRequest::Data(peer, request, channel) => {
                    let shared = self.clone();
                    tasks.spawn(async move {
                        let reply = shared.answer_request(peer, request).await;
                        shared.network.reply_with_data(channel, reply);
                    });
                }
            }
        }
    }

    async fn answer_request(&self, peer: PeerId, request: DataRequest) -> DataReply {
        let refuse = |reason: &str| DataReply::Refused(reason.into());
        match request {
            DataRequest::Withdraw(offer_id) => {
                self.withdraw(peer, offer_id);
                DataReply::Withdrawn
            }
            DataRequest::Search(query) => {
                let index = self.index.clone();
                let search = blocking(move || Ok(index.search(&query)));
                DataReply::Files(search.await.unwrap_or_default())
            }
            DataRequest::Folder(name) => self.folders.answer(&name),
            DataRequest::Hashes { file, page } => match self.source(peer, file, None).await {
                None => DataReply::NotOffered,
                Some(source) => source
                    .1
                    .page(page as usize)
                    .map_or_else(|| refuse("there are no such hashes"), DataReply::Data),
            },
            DataRequest::Chunk {
                file,
                index,
                received,
            } => {
                let Some(source) = self.source(peer, file, Some(received)).await else {
                    return DataReply::NotOffered;
                };
                let read = move || source.0.read_chunk(&source.1, index as usize);
                match blocking(read).await {
                    Ok(Some(chunk)) => DataReply::Data(chunk),
                    Ok(None) => refuse("the file has changed"),
                    Err(_) => refuse("the sender can no longer read the file"),
                }
            }
        }
    }

    /// Find a file that a peer requests from us. Whether we have one is nobody's
    /// business unless it is offered or shared.
    async fn source(
        &self,
        peer: PeerId,
        file: ContentId,
        received: Option<u64>,
    ) -> Option<Arc<(SourceFile, ChunkHashes)>> {
        if let Some(offered) = self.offered_source(peer, file, received) {
            return Some(offered);
        }
        let mut sources = self.folders.sources(file);
        sources.extend(self.index.get(file).map(|file| file.source.clone()));
        if sources.is_empty() {
            return None;
        }
        // A file is not shared any more once it is changed, even where it is not
        let find = move || Ok(sources.into_iter().find(|source| source.0.is_current()));
        blocking(find).await.ok()?
    }

    /// Find a file that we have offered to a peer, and note how much of it it has
    fn offered_source(
        &self,
        peer: PeerId,
        file: ContentId,
        received: Option<u64>,
    ) -> Option<Arc<(SourceFile, ChunkHashes)>> {
        let mut entries = self.entries();
        let entry = entries
            .sending(peer, file)
            .find(|entry| entry.source.is_some())?;
        if let Some(received) = received {
            entry.transfer.done = received.min(entry.transfer.size);
        }
        entry.requested();
        let source = entry.source.clone();
        drop(entries);
        self.notify();
        source
    }

    // Receiving

    /// Start or continue to receive a file, unless there is an answer right away
    fn receive_offer(
        self: &Arc<Self>,
        peer: PeerId,
        offer: Offer,
        channel: ResponseChannel<OfferReply>,
    ) -> Result<(), (ResponseChannel<OfferReply>, OfferReply)> {
        let refuse = |channel, reason: &str| Err((channel, OfferReply::Refused(reason.into())));
        if let Err(reason) = check_name(&offer.name) {
            return refuse(channel, reason);
        }
        if offer.size > MAX_FILE_SIZE {
            return refuse(channel, "the file is too large");
        }

        let mut entries = self.entries();
        // The sender may have missed how this has ended
        if let Some(reply) = entries.history.answer(peer, &offer) {
            return Err((channel, reply));
        }
        if entries.withdrawn.contains(&(peer, offer.id)) {
            return refuse(channel, Stop::Withdrawn.reason());
        }
        let is_other = |entry: &mut Entry| entry.is_receiving() && entry.file != Some(offer.file);
        if entries.offered(peer, offer.id).is_some_and(is_other) {
            return refuse(channel, "this is being offered as another file");
        }
        let same = |entry: &&mut Entry| entry.is_receiving() && entry.file == Some(offer.file);
        if let Some(entry) = entries.by_id.values_mut().find(same) {
            if entry.peer != peer {
                return refuse(channel, "the receiver is getting this file already");
            }
            if entry.transfer.state.has_ended() {
                // It takes a moment to clean up after that
                return Err((channel, OfferReply::Interrupted));
            }
            // This is part of what our user has accepted. The name could have
            // been changed, but we use the one that we know.
            if entry.transfer.size != offer.size {
                return refuse(channel, "the size of the file is wrong");
            }
            // If the sender has started over, nobody waits for an answer to the
            // earlier offer. Withdrawing that one does not end this one.
            entry.offer_id = offer.id;
            entry.send(Event::Offered(channel));
            return Ok(());
        }

        let accepted = self.policy.everyone || self.policy.peers.contains(&peer);
        if !accepted && !self.policy.ask && entries.attendants == 0 {
            return refuse(channel, "the receiver does not accept files from you");
        }
        let incoming = entries.by_id.values().filter(|entry| entry.is_receiving());
        let (count, by_peer) = incoming.fold((0, 0), |(count, by_peer), entry| {
            (count + 1, by_peer + usize::from(entry.peer == peer))
        });
        if count >= MAX_INCOMING || by_peer >= MAX_INCOMING_PER_PEER {
            return refuse(channel, "the receiver is waiting for too many files");
        }

        let transfer = Transfer {
            id: 0,
            direction: Direction::Receiving,
            peer: peer.to_string(),
            sources: None,
            name: offer.name.clone(),
            size: offer.size,
            done: 0,
            state: if accepted {
                TransferState::Waiting
            } else {
                TransferState::Asking
            },
            path: None,
        };
        let Ok(id) = entries.add(transfer, peer, offer.id) else {
            return refuse(channel, STORAGE_FAILED);
        };
        let (events_tx, events) = mpsc::unbounded_channel();
        if let Ok(entry) = entries.get(id) {
            entry.file = Some(offer.file);
            entry.events = Some(events_tx);
        }
        let incoming = Incoming {
            id,
            peers: vec![peer],
            offer,
            channel: Some(channel),
            wanted: None,
            events: Events(events),
        };
        entries.spawn(id, self.clone().receive(incoming, accepted));
        drop(entries);
        self.notify();
        Ok(())
    }

    fn withdraw(&self, peer: PeerId, offer_id: OfferId) {
        let mut entries = self.entries();
        if entries.withdrawn.len() >= MAX_WITHDRAWN {
            entries.withdrawn.pop_front();
        }
        entries.withdrawn.push_back((peer, offer_id));
        if let Some(entry) = entries.offered(peer, offer_id)
            && !entry.finishing
            && !entry.transfer.state.has_ended()
        {
            // What we have so far is kept, in case the file is sent again
            let id = entry.transfer.id;
            let state = TransferState::Failed(Stop::Withdrawn.reason().into());
            entries.stop(id, state, Stop::Withdrawn);
        }
        drop(entries);
        self.notify();
    }

    async fn receive(self: Arc<Self>, mut incoming: Incoming, accepted: bool) {
        let result = self.try_receive(&mut incoming, accepted).await;
        let failed = |error: &str| TransferState::Failed(error.into());
        let (reply, state) = match result {
            Ok(path) => {
                info!("Received {}", path.display());
                let state = match incoming.wanted.take() {
                    Some(wanted) => match self.share_received(wanted, path.clone()).await {
                        Ok(()) => TransferState::Done,
                        Err(e) => failed(&format!("it was received, but cannot be shared: {e}")),
                    },
                    None => TransferState::Done,
                };
                self.update(incoming.id, |transfer| {
                    transfer.done = transfer.size;
                    transfer.path = Some(path);
                });
                (OfferReply::Received, state)
            }
            // The state is set already, so this one is not used
            Err(Failure::Stopped(stop)) => (stop.reply(), TransferState::Cancelled),
            Err(Failure::Offered(_)) => (
                OfferReply::Interrupted,
                failed("the file was offered again"),
            ),
            Err(Failure::Interrupted(error)) => (OfferReply::Interrupted, failed(&error)),
            Err(Failure::Failed(error)) => (OfferReply::Refused(error.clone()), failed(&error)),
            Err(Failure::Storage(error)) => (
                OfferReply::Refused(STORAGE_FAILED.into()),
                failed(&format!("failed to store the file: {error}")),
            ),
        };
        // Before anything that takes time, because the node can be stopped then
        let (reply, stopped) = self.entries().end(incoming.id, state, reply);
        self.notify();
        let (downloads, file) = (self.downloads.clone(), incoming.offer.file);
        // There may be nothing to delete
        let _ = blocking(move || {
            if stopped == Some(Stop::Cancelled) {
                downloads.discard(file)
            } else {
                downloads.discard_empty(file)
            }
        })
        .await;
        // The sender may have just offered it again, and gets the same answer
        while let Ok(event) = incoming.events.0.try_recv() {
            if let Event::Offered(channel) = event {
                incoming.channel = Some(channel);
            }
        }
        // Again, as there may be space on the disk now that there was not before
        self.entries().record(incoming.id, &reply);
        if let Some(channel) = incoming.channel {
            self.network.reply_to_offer(channel, reply);
        }
    }

    async fn try_receive(
        self: &Arc<Self>,
        incoming: &mut Incoming,
        accepted: bool,
    ) -> Result<PathBuf, Failure> {
        if !accepted {
            self.wait_for_answer(incoming).await?;
        }
        loop {
            match self.download(incoming).await {
                Err(Failure::Offered(channel)) => incoming.channel = Some(channel),
                // Others can still have a file if what we got was not usable
                Err(Failure::Interrupted(error) | Failure::Failed(error))
                    if incoming.wanted.is_some() =>
                {
                    info!("Getting {} was interrupted: {error}", incoming.offer.name);
                    self.find_other_peers(incoming, error).await?;
                }
                Err(Failure::Interrupted(error)) => {
                    info!("Receiving {} was interrupted: {error}", incoming.offer.name);
                    self.wait_for_sender(incoming).await?;
                }
                result => return result,
            }
            self.set_state(incoming.id, TransferState::Waiting);
        }
    }

    async fn wait_for_answer(&self, incoming: &mut Incoming) -> Result<(), Failure> {
        // There is no event for the sender going away
        let mut check = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                biased;
                event = incoming.events.0.recv() => match event {
                    Some(Event::Accepted) => return Ok(()),
                    Some(Event::Offered(channel)) => incoming.channel = Some(channel),
                    Some(Event::Stopped(stop)) => return Err(Failure::Stopped(stop)),
                    // The entry is gone, which only happens after the end
                    None => return Err(Failure::Stopped(Stop::Declined)),
                },
                _ = check.tick() => {
                    let channel = incoming.channel.as_ref();
                    if !channel.is_some_and(ResponseChannel::is_open) {
                        // Unless the user has just answered
                        self.end_question(incoming.id);
                    }
                }
            }
        }
    }

    /// Stop asking about a file, because the sender went away
    fn end_question(&self, id: u64) {
        let mut entries = self.entries();
        if let Ok(entry) = entries.get(id)
            && entry.transfer.state == TransferState::Asking
        {
            let state = TransferState::Failed(Stop::Unanswered.reason().into());
            entries.stop(id, state, Stop::Unanswered);
        }
        drop(entries);
        self.notify();
    }

    /// Wait until the sender offers the file again
    async fn wait_for_sender(&self, incoming: &mut Incoming) -> Result<(), Failure> {
        self.set_state(incoming.id, TransferState::Interrupted);
        if let Some(channel) = incoming.channel.take() {
            self.network
                .reply_to_offer(channel, OfferReply::Interrupted);
        }
        let wait = tokio::time::sleep(WAIT_FOR_SENDER);
        match incoming.events.or(wait).await {
            Err(Failure::Offered(channel)) => {
                incoming.channel = Some(channel);
                Ok(())
            }
            Err(e) => Err(e),
            Ok(()) => Err(Failure::Interrupted("the sender did not come back".into())),
        }
    }

    /// Returns where the file is
    async fn download(self: &Arc<Self>, incoming: &mut Incoming) -> Result<PathBuf, Failure> {
        let id = incoming.id;
        let _slot = incoming.events.or(self.take_slot(id)).await?;
        self.confirm(incoming).await?;
        let Incoming {
            peers,
            offer,
            wanted,
            events,
            ..
        } = incoming;
        let (network, mut unused) = (self.network.clone(), HashSet::new());
        let confirmed = wanted.as_ref().and_then(|wanted| wanted.confirmed.as_ref());
        let hashes = match confirmed {
            Some((_, hashes)) => hashes.clone(),
            None => {
                let peers = peers.clone();
                let mut sources = Sources::new(network.clone(), offer.file, peers, &mut unused);
                events.or(sources.hashes(|_| offer.size)).await??
            }
        };
        let (downloads, progress) = (self.downloads.clone(), self.progress(id));
        let open = blocking(move || PartialFile::open(downloads, hashes, progress)).await;
        // It also fails because of these
        events.check_all()?;
        let (mut partial, missing) = open?;

        let mut done = offer.size;
        for index in &missing {
            done -= partial.hashes().chunk_size(*index).unwrap_or_default() as u64;
        }
        // Not before this, as it takes long to check a large file that we have in part
        let now = Instant::now();
        let mut deadline = now + RETRY_FOR;
        // A file that is offered can only come from the one who offers it
        let (from, bad, mut retries) = match wanted {
            Some(wanted) => {
                wanted.started = now;
                // What was there before is no progress
                wanted.retries.done = done;
                deadline = now + wanted.retries.remaining();
                let retries = Some((&mut wanted.retries, &mut wanted.started));
                (Some(&wanted.from), &mut wanted.bad, retries)
            }
            None => (None, &mut unused, None),
        };
        let sources = Sources::new(network, offer.file, peers.clone(), bad);
        let mut chunks = Chunks::new(sources, missing);
        let more_peers = async || match from {
            Some(from) => self.more_peers(offer.file, from).await,
            None => std::future::pending().await,
        };
        let mut found_more = pin!(more_peers());
        loop {
            self.update(id, |transfer| {
                transfer.done = done;
                transfer.state = TransferState::Active;
                if let Some(count) = &mut transfer.sources {
                    *count = chunks.sources.peers().len();
                }
            });
            let next = async {
                tokio::select! {
                    chunk = chunks.next(partial.hashes(), done) => Either::Left(chunk),
                    found = &mut found_more => Either::Right(found),
                }
            };
            // There can always be another peer that does not send anything either
            let next = tokio::time::timeout_at(deadline, next);
            let next = events.or(next).await?;
            let too_long = |_| Failure::Interrupted(TOO_LONG.into());
            let (index, chunk) = match next.map_err(too_long)? {
                Either::Left(chunk) => match chunk? {
                    Some(chunk) => chunk,
                    None => break,
                },
                Either::Right(found) => {
                    for (peer, file) in found {
                        if file.details.size == offer.size {
                            chunks.sources.add(peer);
                        }
                    }
                    found_more.set(more_peers());
                    continue;
                }
            };
            let now = Instant::now();
            deadline = now + RETRY_FOR;
            done += chunk.len() as u64;
            if let Some((retries, started)) = &mut retries {
                retries.advance(done);
                **started = now;
            }
            let write = blocking(move || partial.write(index, &chunk).map(|()| partial));
            partial = write.await?;
        }

        // From here on it cannot be stopped any more. If it is offered again, the
        // sender gets its answer in a moment.
        if !self.start_finishing(id) {
            events.check_all()?;
            return Err(Failure::Stopped(Stop::Cancelled));
        }
        let (shared, name) = (self.clone(), offer.name.clone());
        let finish = blocking(move || {
            let received = partial.finish(&name)?;
            // Also if the node is being stopped and nobody waits for this any more.
            // Otherwise the file would be received again.
            shared.entries().record(id, &OfferReply::Received);
            Ok(received)
        });
        Ok(finish.await?)
    }

    /// Returns false if the transfer was stopped before
    fn start_finishing(&self, id: u64) -> bool {
        let mut entries = self.entries();
        let Ok(entry) = entries.get(id) else {
            return false;
        };
        entry.finishing = !entry.transfer.state.has_ended();
        entry.finishing
    }
}

async fn open_downloads(dir: PathBuf) -> DomainResult<Arc<Downloads>> {
    // A node that was just stopped can take a moment to finish what it was doing
    let mut attempts = 20;
    loop {
        let path = dir.clone();
        match blocking(move || Downloads::open(path)).await {
            Ok(downloads) => return Ok(Arc::new(downloads)),
            Err(e) if e.kind() != io::ErrorKind::WouldBlock => {
                return Err(format!("Failed to use {}: {e}", dir.display()).into());
            }
            Err(_) if attempts == 0 => {
                let error = "This node or another one stores its files already in";
                return Err(format!("{error} {}", dir.display()).into());
            }
            Err(_) => attempts -= 1,
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Run something that blocks, such as reading a file
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sending_is_given_up_unless_there_is_progress() {
        let second = Duration::from_secs(1);
        let mut retries = Retries::default();
        assert_eq!(retries.next(0, second), Some(FIRST_RETRY));
        assert_eq!(retries.next(0, second), Some(2 * FIRST_RETRY));
        // Progress starts it all over
        assert_eq!(retries.next(1, second), Some(FIRST_RETRY));
        // Which reporting the same again does not
        let delays: Vec<_> = std::iter::from_fn(|| retries.next(1, second)).collect();
        assert!(delays.iter().all(|delay| *delay <= MAX_RETRY_DELAY));
        let waited: Duration = delays.iter().sum();
        assert!(waited > RETRY_FOR / 2 && waited <= RETRY_FOR + MAX_RETRY_DELAY);

        // One long attempt that leads nowhere is enough
        let mut retries = Retries::default();
        assert_eq!(retries.remaining(), RETRY_FOR);
        retries.wasted = RETRY_FOR / 2;
        assert_eq!(retries.remaining(), RETRY_FOR / 2);
        retries.wasted = RETRY_FOR;
        assert!(retries.remaining() > second);
        // What is wasted after something has arrived counts as well
        retries.advance(1);
        assert_eq!(retries.remaining(), RETRY_FOR);
        assert_eq!(retries.next(1, 2 * RETRY_FOR), None);
        assert_eq!(Retries::default().next(0, 2 * RETRY_FOR), None);
        assert!(Retries::default().next(1, 2 * RETRY_FOR).is_some());
    }

    fn open_entries(dir: &std::path::Path) -> Entries {
        let data_dir = DataDir::open(dir).unwrap();
        Entries::new(History::open(data_dir.into()).unwrap())
    }

    fn transfer(direction: Direction, state: TransferState) -> Transfer {
        Transfer {
            id: 0,
            direction,
            peer: String::new(),
            sources: None,
            name: "a.txt".into(),
            size: 0,
            done: 0,
            state,
            path: None,
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_transfer_with_an_odd_path_can_be_shown() {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::OsStr::from_bytes(b"/x/\xff/a.txt");
        let transfer = Transfer {
            path: Some(path.into()),
            ..transfer(Direction::Receiving, TransferState::Done)
        };
        let json = serde_json::to_string(&transfer).unwrap();
        let shown: Transfer = serde_json::from_str(&json).unwrap();
        assert_eq!(shown.path, Some("/x/\u{fffd}/a.txt".into()));
    }

    #[test]
    fn only_so_many_ended_transfers_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = open_entries(dir.path());
        let add = |entries: &mut Entries, state| {
            let transfer = transfer(Direction::Sending, state);
            entries.add(transfer, PeerId::random(), 0).unwrap()
        };
        let waiting = add(&mut entries, TransferState::Waiting);
        // Many can end at the same time
        for _ in 0..MAX_ENDED + 20 {
            add(&mut entries, TransferState::Active);
        }
        for entry in entries.by_id.values_mut().skip(1) {
            entry.transfer.state = TransferState::Done;
        }
        let last = add(&mut entries, TransferState::Done);
        assert_eq!(entries.by_id.len(), 1 + MAX_ENDED);
        for id in [waiting, last - 1, last] {
            assert!(entries.by_id.contains_key(&id), "{id}");
        }
    }

    #[test]
    fn stopping_is_final_at_once() {
        let offer = |id| Offer {
            id,
            file: ChunkHashes::from_pages(0, &[]).unwrap().id(),
            name: "a.txt".into(),
            size: 0,
        };
        let stops = [
            Stop::Declined,
            Stop::Cancelled,
            Stop::Withdrawn,
            Stop::Unanswered,
        ];
        let dir = tempfile::tempdir().unwrap();
        let peer = PeerId::random();
        for (offer_id, stop) in (0..).zip(stops) {
            let mut entries = open_entries(dir.path());
            let transfer = transfer(Direction::Receiving, TransferState::Asking);
            let id = entries.add(transfer, peer, offer_id).unwrap();
            entries.get(id).unwrap().file = Some(offer(offer_id).file);
            entries.stop(id, TransferState::Cancelled, stop);
            drop(entries);

            // There was no task that could have done anything about it. We can ask
            // again only if there was no answer.
            let expected = (stop != Stop::Unanswered).then(|| stop.reply());
            let history = open_entries(dir.path()).history;
            assert_eq!(history.answer(peer, &offer(offer_id)), expected);
        }
    }

    #[test]
    fn stopping_counts_more_than_a_later_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = open_entries(dir.path());
        let mut add = |offer_id| {
            let transfer = transfer(Direction::Receiving, TransferState::Active);
            entries.add(transfer, PeerId::random(), offer_id).unwrap()
        };
        let (cancelled, failed) = (add(1), add(2));
        let state = TransferState::Failed("the disk is full".into());
        let reply = OfferReply::Refused(STORAGE_FAILED.into());

        entries.stop(cancelled, TransferState::Cancelled, Stop::Cancelled);
        let end = entries.end(cancelled, state.clone(), reply.clone());
        assert!(end == (Stop::Cancelled.reply(), Some(Stop::Cancelled)));
        let entry = entries.get(cancelled).unwrap();
        assert_eq!(entry.transfer.state, TransferState::Cancelled);

        assert!(entries.end(failed, state.clone(), reply.clone()) == (reply, None));
        assert_eq!(entries.get(failed).unwrap().transfer.state, state);
    }

    #[tokio::test(start_paused = true)]
    async fn time_to_decide_is_not_wasted() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = open_entries(dir.path());
        let transfer = transfer(Direction::Sending, TransferState::Preparing);
        let id = entries.add(transfer, PeerId::random(), 1).unwrap();
        let entry = entries.get(id).unwrap();
        let minute = Duration::from_secs(60);

        entry.start_offer();
        tokio::time::advance(6 * minute).await;
        entry.requested();
        tokio::time::advance(minute).await;
        entry.requested();
        tokio::time::advance(minute).await;
        assert_eq!(entry.interrupted(), 2 * minute);

        // A late request from before does not count for the next offer
        entry.requested();
        tokio::time::advance(minute).await;
        entry.start_offer();
        tokio::time::advance(minute).await;
        assert_eq!(entry.interrupted(), Duration::ZERO);
    }
}
