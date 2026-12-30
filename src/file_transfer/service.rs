//! Sends and receives files.
//!
//! The sender offers a file and keeps offering it when the connection is lost, see
//! `sending`. The receiver decides, fetches the chunks it does not have yet, and
//! verifies them, see `receiving`. The messages are in [`crate::protocol`].
//!
//! Files can also be shared, with everybody or only with some peers, see `sharing`.
//! Those find them with `search`, and get them as in `getting`.
//!
//! This is what all of that has in common: the list of transfers, and how many of
//! them may be under way. Whole folders are not among the transfers, see `folders`.

mod answering;
mod entries;
mod folders;
mod getting;
mod receiving;
mod retries;
mod search;
mod sending;
mod sharing;

use self::entries::{Entries, Entry, Event, Stop};
use self::folders::Folders;
pub use self::folders::{Folder, FolderState};
pub use self::search::{FoundFile, MAX_FOUND};
use self::sending::Outgoing;
pub use self::sharing::OwnFile;
use super::files::{Downloads, SourceFile};
use super::folders::FolderStore;
use super::history::History;
use super::index::Index;
use super::transfer::{AcceptPolicy, Direction, Transfer, TransferState};
use crate::core::DomainResult;
use crate::infrastructure::data_dir::DataDir;
use crate::infrastructure::network::{IncomingRequest, LibP2pNetworkService, RequestError};
use crate::protocol::{DataRequest, MAX_DOWNLOADS, MAX_OFFERS, check_name, printable};
use libp2p::Multiaddr;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::task::{AbortHandle, JoinSet};

/// How many of the [`MAX_DOWNLOADS`] can be files that the same peer offers, so
/// that it cannot keep all others waiting
const MAX_DOWNLOADS_PER_PEER: usize = 4;

/// How often to look for files that nobody is going to continue
const CLEANUP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// The transfers of a node, which end when this is dropped
pub struct Transfers {
    shared: Arc<Shared>,
    requests: AbortHandle,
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
        let outgoing = Outgoing {
            shared: self.shared.clone(),
            id,
            peer,
            addr,
        };
        entries.spawn(id, outgoing.send(source));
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

/// Somebody who can be asked about files until this is dropped, see
/// [`Transfers::attend`]
pub struct Attendant(Arc<Shared>);

impl Drop for Attendant {
    fn drop(&mut self) {
        self.0.entries().attendants -= 1;
    }
}

/// What all tasks of the transfers work with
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
