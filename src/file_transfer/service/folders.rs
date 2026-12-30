//! Folders that we share, and copies of those that others share.
//!
//! Each folder has a task. For one that we share, it looks for changes, and makes a
//! new list after each, see `shared`. For a copy, it asks for the list, and gets what
//! is missing, see `synced`. What happens to files that are there already is decided
//! in [`crate::file_transfer::folders`].
//!
//! This is what both have in common: the list of folders, and starting and stopping
//! their tasks.

mod getting;
mod shared;
mod synced;

use self::shared::SharedFolder;
use self::synced::SyncedFolder;
use super::super::access::Access;
use super::super::files::Downloads;
use super::super::folders::{self, Contents, FolderStore, Source, Stored};
use super::super::index;
use super::{Shared, Transfers, blocking, open_downloads};
use crate::core::DomainResult;
use crate::protocol::{ContentId, DataReply, DataRequest, MAX_COPIED, check_name, printable};
use libp2p::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedMutexGuard, Semaphore};
use tokio::task::AbortHandle;

/// How often to look for changes, unless that takes long, or a peer is away
const MIN_INTERVAL: Duration = Duration::from_secs(10);
const MAX_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FolderState {
    /// Looking at the files for the first time
    Checking,
    /// Getting files from the peer
    Syncing,
    /// Everything is as it should be, or was a moment ago
    Ready,
    /// This is tried again
    Failed(String),
}

/// A folder that we share, or have a copy of
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Folder {
    pub name: String,
    pub path: String,
    /// Who shares the folder, if this is a copy
    pub peer: Option<String>,
    /// Who can get the folder, if we share it
    pub access: Option<Access>,
    /// How many files are shared, and their size
    pub files: usize,
    pub size: u64,
    /// How many of them a copy does not have yet, and how much of `size` it has
    pub missing: usize,
    pub done: u64,
    /// Files that are not copied because our user has put something else there
    pub kept: usize,
    /// Files that cannot be shared or copied, for example because of their names
    pub skipped: usize,
    pub state: FolderState,
}

impl Folder {
    fn new(stored: &Stored) -> Self {
        Self {
            name: stored.name.clone(),
            path: stored.dir.display().to_string(),
            peer: stored.peer().map(|peer| peer.to_string()),
            access: stored.access().cloned(),
            files: 0,
            size: 0,
            missing: 0,
            done: 0,
            kept: 0,
            skipped: 0,
            state: FolderState::Checking,
        }
    }
}

pub(super) struct Folders {
    store: FolderStore,
    entries: Mutex<Entries>,
    /// Locked while a folder is added or removed. Otherwise the end of one could undo
    /// the other.
    changing: Arc<tokio::sync::Mutex<()>>,
    downloads: Semaphore,
    /// Shared by those who put files in a copy, so that removing one can wait until
    /// they are done
    placing: RwLock<()>,
    /// Ends the waiting time until folders are looked at again
    check: Notify,
}

#[derive(Default)]
struct Entries {
    last_id: u64,
    list: Vec<Entry>,
    /// The service was dropped, so nothing may be started any more
    closed: bool,
}

struct Entry {
    id: u64,
    folder: Folder,
    /// What to remove from the disk along with this
    stored: Stored,
    /// Everything that others can get, including the list itself
    sources: HashMap<ContentId, Arc<Source>>,
    listing: Option<(ContentId, u64)>,
    /// Tells work that blocks when this is gone
    _wanted: Arc<()>,
    task: Option<AbortHandle>,
}

impl Entry {
    fn is_shared_with(&self, peer: &PeerId) -> bool {
        let access = self.stored.access();
        access.is_some_and(|access| access.allows(peer))
    }
}

impl Drop for Entry {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Folders {
    pub(super) fn new(store: FolderStore) -> Self {
        Self {
            store,
            entries: Mutex::default(),
            changing: Arc::default(),
            downloads: Semaphore::new(MAX_COPIED),
            placing: RwLock::new(()),
            check: Notify::new(),
        }
    }

    fn entries(&self) -> MutexGuard<'_, Entries> {
        self.entries.lock().unwrap()
    }

    pub(super) fn close(&self) {
        let mut entries = self.entries();
        entries.closed = true;
        entries.list.clear();
    }

    /// Files with these contents in the folders that we share with a peer
    pub(super) fn sources(&self, file: ContentId, peer: &PeerId) -> Vec<Arc<Source>> {
        let entries = self.entries();
        let shared = entries.list.iter().filter(|e| e.is_shared_with(peer));
        let sources = shared.filter_map(|entry| entry.sources.get(&file));
        sources.cloned().collect()
    }

    /// If we share this folder by the same name already, end that, so that it can be
    /// shared with others. What we know about its files is kept, as it takes long to
    /// read them.
    fn take_over(&self, mut stored: Stored) -> Stored {
        let mut entries = self.entries();
        let is_same = |entry: &Entry| {
            !entry.stored.is_copy()
                && entry.stored.dir == stored.dir
                && entry.stored.name == stored.name
        };
        if let Contents::Shared { files, .. } = &mut stored.contents
            && let Some(index) = entries.list.iter().position(is_same)
            && let Contents::Shared { files: known, .. } =
                &entries.list.remove(index).stored.contents
        {
            *files = known.clone();
        }
        stored
    }

    /// Tell a peer where to find the list of a folder
    pub(super) fn answer(&self, name: &str, peer: &PeerId) -> DataReply {
        let entries = self.entries();
        let mut shared = entries.list.iter().filter(|e| e.is_shared_with(peer));
        match shared.find(|entry| entry.folder.name == name) {
            None => DataReply::NotOffered,
            Some(entry) => match entry.listing {
                Some((listing, size)) => DataReply::Folder { listing, size },
                None => DataReply::Refused("the folder is still being read".into()),
            },
        }
    }
}

impl Transfers {
    /// Share what is in a folder with whoever `access` allows and knows its name, which
    /// is that of the directory unless another one is given. Sharing it again by the
    /// same name changes who can get it.
    pub async fn share_folder(
        &self,
        path: PathBuf,
        name: Option<String>,
        access: Access,
    ) -> DomainResult<Folder> {
        let shown = printable(&path.to_string_lossy());
        let failed = |e: io::Error| format!("Cannot share {shown}: {e}");
        let data_dir = self.shared.data_dir.clone();
        let dir = blocking(move || canonical_dir(&path, data_dir.path())).await;
        let dir = dir.map_err(failed)?;
        let name = name.or_else(|| Some(dir.file_name()?.to_str()?.to_string()));
        let name = name.ok_or("This folder needs a name to be shared by")?;
        check_name(&name).map_err(|e| failed(io::Error::other(e)))?;
        let stored = Stored {
            name,
            dir,
            contents: Contents::Shared {
                files: Arc::default(),
                access,
            },
        };
        self.shared.add_folder(stored).await
    }

    /// Keep a copy of a folder that a peer shares in `path`, from now on. Files that
    /// are there already are not lost.
    pub async fn sync_folder(
        &self,
        peer: Multiaddr,
        name: String,
        path: PathBuf,
    ) -> DomainResult<Folder> {
        check_name(&name).map_err(|e| format!("This is not the name of a folder: {e}"))?;
        let network = &self.shared.network;
        let peer_id = network.connect_to_peer(peer.clone()).await?;
        let addr = peer
            .with_p2p(peer_id)
            .map_err(|addr| format!("{addr} does not belong to {peer_id}"))?;
        let request = DataRequest::Folder(name.clone());
        match network.request_data(peer_id, request).await? {
            // It may still have to be read
            DataReply::Folder { .. } | DataReply::Refused(_) => {}
            DataReply::NotOffered => {
                let error = format!("The peer does not share a folder named {name} with us");
                return Err(error.into());
            }
            _ => return Err("The peer sent a wrong reply".into()),
        }

        let shown = printable(&path.to_string_lossy());
        let failed = |e: io::Error| format!("Cannot keep a copy in {shown}: {e}");
        let data_dir = self.shared.data_dir.clone();
        let dir = blocking(move || {
            fs::create_dir_all(&path)?;
            canonical_dir(&path, data_dir.path())
        });
        let stored = Stored {
            name,
            dir: dir.await.map_err(failed)?,
            contents: Contents::Copy {
                addr,
                files: Arc::default(),
                coming: Arc::default(),
            },
        };
        self.shared.add_folder(stored).await
    }

    /// The folders that we share or have a copy of
    pub fn folders(&self) -> Vec<Folder> {
        let entries = self.shared.folders.entries();
        entries.list.iter().map(|e| e.folder.clone()).collect()
    }

    /// Look for changes in all folders now, rather than in a while
    pub fn check_folders(&self) {
        self.shared.folders.check.notify_waiters();
    }

    /// Stop sharing a folder, and keeping a copy in it. What is in it stays. Returns
    /// what that was.
    pub async fn remove_folder(&self, path: PathBuf) -> DomainResult<Vec<Folder>> {
        let given = path.clone();
        let resolve = blocking(move || Ok(fs::canonicalize(&given).unwrap_or(given)));
        let dir = resolve.await?;
        let changing = self.shared.folders.changing.clone().lock_owned().await;
        let found: Vec<_> = {
            let entries = self.shared.folders.entries();
            let entries = entries.list.iter().map(|e| (e.id, e.stored.clone()));
            let is_meant = |(_, stored): &(_, Stored)| stored.dir == dir || stored.dir == path;
            entries.filter(is_meant).collect()
        };
        if found.is_empty() {
            let path = printable(&path.to_string_lossy());
            return Err(format!("{path} is not a folder that is shared or synced").into());
        }
        let shared = self.shared.clone();
        let removed = blocking(move || {
            // Until this is done, even if nobody waits for it
            let _changing = changing;
            let mut folders = Vec::new();
            for (id, stored) in found {
                // If this fails, it would be back after a restart, so it goes on now
                shared.folders.store.remove(&stored)?;
                folders.extend(shared.stop_folder(id));
                // It can have been stored again before it was stopped
                shared.folders.store.remove(&stored)?;
            }
            Ok(folders)
        });
        let removed = removed.await;
        Ok(removed.map_err(|e| format!("Failed to remove the folder: {e}"))?)
    }
}

impl Shared {
    /// Go on with the folders from before the node was stopped
    pub(super) fn restore_folders(self: &Arc<Self>, folders: Vec<Stored>) {
        for stored in folders {
            if let Ok(handle) = self.insert_folder(&stored) {
                self.start_folder(handle, stored, None);
            }
        }
    }

    async fn add_folder(self: &Arc<Self>, stored: Stored) -> DomainResult<Folder> {
        let changing = self.folders.changing.clone().lock_owned().await;
        let stored = self.folders.take_over(stored);
        let handle = self.insert_folder(&stored)?;
        // Undoes that if this fails or is dropped before the end. Then nobody gets a
        // folder that was shared with others before, rather than those who should not.
        let mut added = Added(Some((handle.clone(), stored.clone(), changing)));

        let downloads = match stored.is_copy() {
            true => Some(open_downloads(stored.dir.clone()).await?),
            false => None,
        };
        handle
            .save(stored.clone())
            .await
            .map_err(|e| format!("Failed to store the folder: {e}"))?;
        let folder = Folder::new(&stored);
        self.start_folder(handle, stored, downloads);
        added.0 = None;
        self.notify();
        Ok(folder)
    }

    /// Fails if there is one that gets in the way
    fn insert_folder(self: &Arc<Self>, stored: &Stored) -> DomainResult<FolderHandle> {
        let mut entries = self.folders.entries();
        for entry in &entries.list {
            let same_kind = entry.stored.is_copy() == stored.is_copy();
            if same_kind && entry.stored.dir == stored.dir {
                let relation = if stored.is_copy() { "synced" } else { "shared" };
                let Folder { path, name, .. } = &entry.folder;
                return Err(format!("{path} is {relation} already, as {name}").into());
            }
            if same_kind && !stored.is_copy() && entry.stored.name == stored.name {
                let Folder { path, name, .. } = &entry.folder;
                return Err(format!("{path} is shared as {name} already").into());
            }
        }
        entries.last_id += 1;
        let wanted = Arc::new(());
        let handle = FolderHandle {
            shared: self.clone(),
            id: entries.last_id,
            wanted: Arc::downgrade(&wanted),
        };
        entries.list.push(Entry {
            id: handle.id,
            folder: Folder::new(stored),
            stored: stored.clone(),
            sources: HashMap::new(),
            listing: None,
            _wanted: wanted,
            task: None,
        });
        Ok(handle)
    }

    fn start_folder(
        &self,
        handle: FolderHandle,
        stored: Stored,
        downloads: Option<Arc<Downloads>>,
    ) {
        let mut entries = self.folders.entries();
        if entries.closed {
            return;
        }
        let Some(entry) = entries.list.iter_mut().find(|entry| entry.id == handle.id) else {
            return;
        };
        let Stored {
            name,
            dir,
            contents,
        } = stored;
        let task = match contents {
            Contents::Shared { files, access } => {
                tokio::spawn(SharedFolder::new(handle, name, dir, files, access).run())
            }
            Contents::Copy {
                addr,
                files,
                coming,
            } => {
                let folder = SyncedFolder::new(handle, name, dir, addr, files, coming, downloads);
                tokio::spawn(folder.run())
            }
        };
        entry.task = Some(task.abort_handle());
    }

    /// After this, nothing about the folder is stored, and nothing is put in it. This
    /// blocks until those who have started with that are done.
    fn stop_folder(&self, id: u64) -> Option<Folder> {
        let mut entries = self.folders.entries();
        let index = entries.list.iter().position(|entry| entry.id == id);
        let entry = index.map(|index| entries.list.remove(index));
        drop(entries);
        let folder = entry.map(|entry| entry.folder.clone());
        // Even if it was stopped already
        drop(self.folders.placing.write());
        self.notify();
        folder
    }
}

/// What the task of a folder, and whoever adds one, use to change its entry
#[derive(Clone)]
struct FolderHandle {
    shared: Arc<Shared>,
    id: u64,
    /// Whether the entry is still there
    wanted: Weak<()>,
}

impl FolderHandle {
    fn update(&self, change: impl FnOnce(&mut Entry)) {
        let mut entries = self.shared.folders.entries();
        let Some(entry) = entries.list.iter_mut().find(|entry| entry.id == self.id) else {
            return;
        };
        let before = entry.folder.clone();
        change(entry);
        let is_news = entry.folder != before;
        drop(entries);
        if is_news {
            self.shared.notify();
        }
    }

    fn set_state(&self, state: FolderState) {
        self.update(|entry| entry.folder.state = state);
    }

    async fn save(&self, stored: Stored) -> io::Result<()> {
        let (shared, wanted) = (self.shared.clone(), self.wanted.clone());
        blocking(move || shared.folders.store.save(&stored, &wanted)).await
    }

    async fn wait_to_check(&self, interval: Duration) {
        let check = self.shared.folders.check.notified();
        // Either way it is time
        let _ = tokio::time::timeout(interval, check).await;
    }
}

/// Removes a folder again unless it was added completely
struct Added(Option<(FolderHandle, Stored, OwnedMutexGuard<()>)>);

impl Drop for Added {
    fn drop(&mut self) {
        let Some((FolderHandle { shared, id, .. }, stored, changing)) = self.0.take() else {
            return;
        };
        let mut entries = shared.folders.entries();
        entries.list.retain(|entry| entry.id != id);
        drop(entries);
        // It can have been stored already
        let remove = move || {
            let _changing = changing;
            let _ = shared.folders.store.remove(&stored);
        };
        if let Ok(runtime) = Handle::try_current() {
            runtime.spawn_blocking(remove);
        }
    }
}

/// The canonical path of a folder, unless it cannot be one
fn canonical_dir(path: &Path, data_dir: &Path) -> io::Result<PathBuf> {
    let dir = fs::canonicalize(path)?;
    if !dir.is_dir() {
        return Err(io::Error::other("not a directory"));
    }
    if dir.to_str().is_none() {
        return Err(io::Error::other("the path is not valid Unicode"));
    }
    // Others could get the key of this node, or put something next to it
    let data_dir = fs::canonicalize(data_dir)?;
    if data_dir.starts_with(&dir) {
        let error = "it contains the data directory of this node, which is secret";
        return Err(io::Error::other(error));
    }
    let own = [index::DIR_NAME, folders::DIR_NAME, "logs"];
    if own.iter().any(|name| dir.starts_with(data_dir.join(name))) {
        return Err(io::Error::other("this node keeps its own files there"));
    }
    Ok(dir)
}

/// Check that a folder is still where it was when our user has chosen it, and not a
/// link to something else by now
fn check_dir(dir: &Path, data_dir: &Path) -> io::Result<()> {
    if canonical_dir(dir, data_dir)? == dir {
        Ok(())
    } else {
        Err(io::Error::other("there is a link to another folder now"))
    }
}

/// Looking for changes must not keep the computer busy
fn interval_after(took: Duration) -> Duration {
    (20 * took).clamp(MIN_INTERVAL, MAX_INTERVAL)
}
