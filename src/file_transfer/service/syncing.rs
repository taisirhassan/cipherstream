//! Folders that we share, and copies of those that others share.
//!
//! Each folder has a task. For one that we share, it looks for changes, and makes a
//! new list after each. For a copy, it asks for the list, and gets what is missing.
//! See [`super::super::folders`] for what happens to files that are there already.

use super::super::fetch::{Chunks, FetchError, Sources};
use super::super::files::{Downloads, PartialFile, SourceFile, check_name, printable};
use super::super::folders::{
    self, Coming, Comparison, Contents, Copied, Copies, Files, FolderStore, Listed,
    MAX_LISTING_SIZE, Source, Stored, compare, create_parents, find_gone, read_listing, scan,
    write_listing,
};
use super::super::index;
use super::super::types::{CHUNK_SIZE, ContentId, DataReply, DataRequest};
use super::{Shared, Transfers, blocking, open_downloads};
use crate::core::traits::DomainResult;
use futures::stream::{self, StreamExt};
use libp2p::{Multiaddr, PeerId, multiaddr::Protocol};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, RwLock, Weak};
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::{Notify, OwnedMutexGuard, Semaphore};
use tokio::task::AbortHandle;
use tokio::time::Instant;
use tracing::info;

/// How many files are downloaded for all copies at a time
pub(crate) const MAX_COPIED: usize = 4;

/// How often to look for changes, unless that takes long, or a peer is away
const MIN_INTERVAL: Duration = Duration::from_secs(10);
const MAX_INTERVAL: Duration = Duration::from_secs(60);

/// How often to store what a copy has got so far. If the node is killed, the rest is
/// recognized by its contents.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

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
    fn new(stored: &Stored, peer: Option<PeerId>) -> Self {
        Self {
            name: stored.name.clone(),
            path: stored.dir.display().to_string(),
            peer: peer.map(|peer| peer.to_string()),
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

    /// Files with these contents in the folders that we share
    pub(super) fn sources(&self, file: ContentId) -> Vec<Arc<Source>> {
        let entries = self.entries();
        let sources = entries.list.iter().filter_map(|e| e.sources.get(&file));
        sources.cloned().collect()
    }

    pub(super) fn answer(&self, name: &str) -> DataReply {
        let entries = self.entries();
        let mut shared = entries.list.iter().filter(|e| e.folder.peer.is_none());
        match shared.find(|entry| entry.folder.name == name) {
            None => DataReply::NotOffered,
            Some(entry) => match entry.listing {
                Some((listing, size)) => DataReply::Folder { listing, size },
                None => DataReply::Refused("the folder is still being read".into()),
            },
        }
    }
}

/// Why a copy is not up to date
enum Problem {
    /// Nothing else can be done for now
    Fatal(String),
    /// Our user has changed the file just now, so it has to be compared again
    Changed,
    /// Other files may still work
    File(String),
}

/// A copy of a folder, as its task knows it
struct Copy {
    id: u64,
    stored: Stored,
    /// Where the peer that shares it can be found, including its ID
    addr: Multiaddr,
    wanted: Weak<()>,
    downloads: Option<Arc<Downloads>>,
    /// The last list, and how many files in it are not usable
    listing: Option<(ContentId, Arc<Vec<Listed>>, usize)>,
    /// Whether `stored` is on the disk like this
    is_saved: bool,
}

impl Copy {
    /// What we know about its files, and what is going to be there
    fn contents(&mut self) -> (&mut Arc<Copies>, &mut Arc<Coming>) {
        match &mut self.stored.contents {
            Contents::Copy { files, coming, .. } => (files, coming),
            Contents::Shared(_) => unreachable!("only copies are synced"),
        }
    }
}

/// Files to get that have the same contents
type SameFiles = Vec<(Listed, Option<SourceFile>)>;

/// Where to put a file
struct Place<'a> {
    /// That of the copy
    path: &'a Path,
    /// An earlier version that is there
    replaced: Option<SourceFile>,
    /// Whether there still is a copy
    wanted: &'a Weak<()>,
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

impl Transfers {
    /// Share what is in a folder with everybody who connects to us and knows its
    /// name, which is that of the directory unless another one is given
    pub async fn share_folder(&self, path: PathBuf, name: Option<String>) -> DomainResult<Folder> {
        let shown = printable(&path.to_string_lossy());
        let failed = |e: io::Error| format!("Cannot share {shown}: {e}");
        let data_dir = self.shared.data_dir.clone();
        let dir = blocking(move || canonical_dir(&path, data_dir.path())).await;
        let dir = dir.map_err(failed)?;
        let name = name.or_else(|| Some(dir.file_name()?.to_str()?.to_string()));
        let name = name.ok_or("This folder needs a name to be shared by")?;
        check_name(&name).map_err(|e| failed(io::Error::other(e)))?;
        let contents = Contents::Shared(Arc::default());
        let stored = Stored {
            name,
            dir,
            contents,
        };
        self.shared.add_folder(stored, None).await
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
                return Err(format!("The peer does not share a folder named {name}").into());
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
                addr: addr.to_string(),
                files: Arc::default(),
                coming: Arc::default(),
            },
        };
        self.shared.add_folder(stored, Some(addr)).await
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
            let addr = match &stored.contents {
                Contents::Shared(_) => None,
                Contents::Copy { addr, .. } => match addr.parse() {
                    Ok(addr) => Some(addr),
                    Err(_) => continue,
                },
            };
            let peer = addr.as_ref().and_then(peer_of);
            if let Ok((id, wanted)) = self.insert_folder(&stored, peer) {
                self.start_folder(id, wanted, stored, addr, None);
            }
        }
    }

    async fn add_folder(
        self: &Arc<Self>,
        stored: Stored,
        addr: Option<Multiaddr>,
    ) -> DomainResult<Folder> {
        let peer = addr.as_ref().and_then(peer_of);
        let changing = self.folders.changing.clone().lock_owned().await;
        let (id, wanted) = self.insert_folder(&stored, peer)?;
        // Undoes that if this fails or is dropped before the end
        let mut added = Added(Some((self.clone(), id, stored.clone(), changing)));

        let downloads = match stored.is_copy() {
            true => Some(open_downloads(stored.dir.clone()).await?),
            false => None,
        };
        let (shared, saved, still) = (self.clone(), stored.clone(), wanted.clone());
        let save = blocking(move || shared.folders.store.save(&saved, &still));
        save.await
            .map_err(|e| format!("Failed to store the folder: {e}"))?;
        let folder = Folder::new(&stored, peer);
        self.start_folder(id, wanted, stored, addr, downloads);
        added.0 = None;
        self.notify();
        Ok(folder)
    }

    /// Fails if there is one that gets in the way
    fn insert_folder(
        &self,
        stored: &Stored,
        peer: Option<PeerId>,
    ) -> DomainResult<(u64, Weak<()>)> {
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
        let (id, wanted) = (entries.last_id, Arc::new(()));
        let still = Arc::downgrade(&wanted);
        entries.list.push(Entry {
            id,
            folder: Folder::new(stored, peer),
            stored: stored.clone(),
            sources: HashMap::new(),
            listing: None,
            _wanted: wanted,
            task: None,
        });
        Ok((id, still))
    }

    fn start_folder(
        self: &Arc<Self>,
        id: u64,
        wanted: Weak<()>,
        stored: Stored,
        addr: Option<Multiaddr>,
        downloads: Option<Arc<Downloads>>,
    ) {
        let mut entries = self.folders.entries();
        if entries.closed {
            return;
        }
        let Some(entry) = entries.list.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        let shared = self.clone();
        let task = match addr {
            None => tokio::spawn(shared.keep_sharing(id, stored, wanted)),
            Some(addr) => tokio::spawn(shared.keep_syncing(Copy {
                id,
                stored,
                addr,
                wanted,
                downloads,
                listing: None,
                is_saved: true,
            })),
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

    fn update_folder(&self, id: u64, change: impl FnOnce(&mut Entry)) {
        let mut entries = self.folders.entries();
        let Some(entry) = entries.list.iter_mut().find(|entry| entry.id == id) else {
            return;
        };
        let before = entry.folder.clone();
        change(entry);
        let is_news = entry.folder != before;
        drop(entries);
        if is_news {
            self.notify();
        }
    }

    async fn wait_to_check(&self, interval: Duration) {
        let check = self.folders.check.notified();
        // Either way it is time
        let _ = tokio::time::timeout(interval, check).await;
    }

    // Sharing

    async fn keep_sharing(self: Arc<Self>, id: u64, mut stored: Stored, wanted: Weak<()>) {
        let mut is_published = false;
        loop {
            let start = Instant::now();
            let scan = self.scan_folder(id, &mut stored, &mut is_published, &wanted);
            if let Err(e) = scan.await {
                self.update_folder(id, |entry| {
                    entry.folder.state = FolderState::Failed(e.to_string());
                });
            }
            self.wait_to_check(interval_after(start.elapsed())).await;
        }
    }

    /// Look for changes in a folder. `is_published` if others get what is in `stored`.
    async fn scan_folder(
        self: &Arc<Self>,
        id: u64,
        stored: &mut Stored,
        is_published: &mut bool,
        wanted: &Weak<()>,
    ) -> io::Result<()> {
        let Contents::Shared(files) = &stored.contents else {
            unreachable!("copies are not scanned");
        };
        let (dir, known, still) = (stored.dir.clone(), files.clone(), wanted.clone());
        let data_dir = self.data_dir.clone();
        let found = blocking(move || {
            check_dir(&dir, data_dir.path())?;
            scan(&dir, &known, || still.strong_count() > 0)
        });
        let found = found.await?;
        *is_published &= !found.changed;
        self.update_folder(id, |entry| {
            entry.folder.skipped = found.skipped;
            if *is_published {
                entry.folder.state = FolderState::Ready;
            }
        });
        if *is_published {
            return Ok(());
        }

        let files = Arc::new(found.files);
        stored.contents = Contents::Shared(files.clone());
        let (shared, saved, still) = (self.clone(), stored.clone(), wanted.clone());
        let listing = blocking(move || {
            let listing = write_listing(&files)?;
            let store = &shared.folders.store;
            store.save(&saved, &still)?;
            // Last, as this replaces the one that others may be getting
            let listing = store.save_listing(&saved, &listing, &still)?;
            Ok((listing, files))
        });
        let (listing, files) = listing.await?;
        let (listing_id, listing_size) = (listing.1.id(), listing.1.size());
        let mut sources = contents_of(&files);
        sources.insert(listing_id, Arc::new(listing));
        self.update_folder(id, |entry| {
            entry.sources = sources;
            entry.listing = Some((listing_id, listing_size));
            entry.folder.files = files.len();
            entry.folder.size = files.values().map(|source| source.1.size()).sum();
            entry.folder.done = entry.folder.size;
            entry.folder.state = FolderState::Ready;
        });
        *is_published = true;
        Ok(())
    }

    // Syncing

    async fn keep_syncing(self: Arc<Self>, mut copy: Copy) {
        let mut failures = 0;
        loop {
            let id = copy.id;
            let interval = match self.sync_once(&mut copy).await {
                Ok(took) => {
                    failures = 0;
                    interval_after(took)
                }
                Err(problem) => {
                    let (error, interval) = match problem {
                        Problem::Fatal(error) => {
                            let delay = MIN_INTERVAL * 2_u32.saturating_pow(failures);
                            failures += 1;
                            (error, delay.min(MAX_INTERVAL))
                        }
                        Problem::File(error) => (error, MIN_INTERVAL),
                        Problem::Changed => ("a file has just changed".into(), MIN_INTERVAL),
                    };
                    info!("A folder is not up to date: {error}");
                    self.update_folder(id, |entry| {
                        entry.folder.state = FolderState::Failed(error);
                    });
                    interval
                }
            };
            self.wait_to_check(interval).await;
        }
    }

    /// Bring a copy up to date. Returns how long it took to compare it.
    async fn sync_once(self: &Arc<Self>, copy: &mut Copy) -> Result<Duration, Problem> {
        let downloads = self.downloads_of(copy).await?;
        let peer = self.reach(&copy.addr).await?;
        let (listed, unusable) = self.latest_listing(peer, copy).await?;

        let start = Instant::now();
        let dir = copy.stored.dir.clone();
        let (still, list) = (copy.wanted.clone(), listed.clone());
        let (files, coming) = copy.contents();
        let (known, expected) = (files.clone(), coming.clone());
        let compared = blocking(move || {
            let is_wanted = || still.strong_count() > 0;
            let compare = |file: &Listed| {
                let (known, coming) = (known.get(&file.path), expected.get(&file.path));
                compare(&dir, file, known, coming, is_wanted)
            };
            let compared: Vec<_> = list.iter().map(compare).collect();
            let gone = find_gone(&dir, &list, known.keys().chain(expected.keys()));
            Ok((compared, gone))
        });
        let (compared, gone) = compared.await.map_err(storage_problem)?;

        let mut problem = None;
        let (mut missing, mut done, mut kept) = (Vec::new(), 0, 0);
        let mut is_news = false;
        let files = Arc::make_mut(files);
        let mut still_coming = Coming::clone(coming);
        for (file, comparison) in listed.iter().zip(compared) {
            if comparison.is_ok() {
                still_coming.remove(&file.path);
            }
            match comparison {
                Ok(Comparison::Same(copied)) => {
                    done += file.size;
                    is_news |= remember(files, file, copied);
                }
                Ok(Comparison::Missing) => missing.push((file.clone(), None)),
                Ok(Comparison::Outdated(copied)) => {
                    missing.push((file.clone(), Some(copied.source().clone())));
                    is_news |= remember(files, file, copied);
                }
                Ok(Comparison::Kept(copied)) => {
                    kept += 1;
                    if let Some(copied) = copied {
                        is_news |= remember(files, file, copied);
                    }
                }
                Err(e) => {
                    problem.get_or_insert(Problem::File(format!("{}: {e}", file.path)));
                }
            }
        }
        // The rest stays, as some may only be missing in the list while they are being
        // changed
        for path in &gone {
            still_coming.remove(path);
            is_news |= files.remove(path).is_some();
        }
        still_coming.extend(
            missing
                .iter()
                .map(|(file, _)| (file.path.clone(), file.clone())),
        );
        if **coming != still_coming {
            *coming = Arc::new(still_coming);
            is_news = true;
        }
        self.update_folder(copy.id, |entry| {
            let folder = &mut entry.folder;
            folder.files = listed.len();
            folder.size = listed.iter().map(|file| file.size).sum();
            (folder.missing, folder.done, folder.kept) = (missing.len(), done, kept);
            folder.skipped = unusable;
            if !missing.is_empty() {
                folder.state = FolderState::Syncing;
            }
        });
        let took = start.elapsed();
        // Before any of it is there. Otherwise it could seem to be from our user later.
        copy.is_saved &= !is_news;
        self.save_copy(copy).await?;

        let needed: HashSet<_> = missing.iter().map(|(file, _)| file.file).collect();
        let (kept_downloads, unneeded) = (downloads.clone(), needed);
        // If this fails, they only take up some space
        let _ = blocking(move || kept_downloads.discard_others(&unneeded)).await;
        self.get_missing(copy, peer, downloads, missing).await?;
        match problem {
            Some(problem) => Err(problem),
            None => {
                self.update_folder(copy.id, |entry| entry.folder.state = FolderState::Ready);
                Ok(took)
            }
        }
    }

    /// Get files, and remember those that we have
    async fn get_missing(
        self: &Arc<Self>,
        copy: &mut Copy,
        peer: PeerId,
        downloads: Arc<Downloads>,
        missing: SameFiles,
    ) -> Result<(), Problem> {
        let (id, dir, wanted) = (copy.id, copy.stored.dir.clone(), copy.wanted.clone());
        // Those with the same contents one after another, as they would use the same
        // temporary file
        let mut groups: Vec<SameFiles> = Vec::new();
        let mut group_of = HashMap::new();
        for (file, replaced) in missing {
            let group = *group_of.entry(file.file).or_insert(groups.len());
            if group == groups.len() {
                groups.push(Vec::new());
            }
            groups[group].push((file, replaced));
        }
        let get_group = |group: SameFiles| {
            let (dir, downloads, wanted) = (&dir, &downloads, &wanted);
            let get = move |(file, replaced): (Listed, _)| async move {
                let place = Place {
                    path: dir,
                    replaced,
                    wanted,
                };
                let result = self.get_file(id, peer, downloads, &file, place);
                let result = result.await;
                (file.path, file.file, result)
            };
            stream::iter(group).then(get).boxed()
        };
        let results = stream::iter(groups).map(get_group);
        let mut results = std::pin::pin!(results.flatten_unordered(MAX_COPIED));

        let mut problem = None;
        let mut saved = Instant::now();
        while let Some((path, file, result)) = results.next().await {
            match result {
                Ok(source) => {
                    let copied = Copied::new(source, file);
                    Arc::make_mut(copy.contents().0).insert(path, copied);
                    copy.is_saved = false;
                    self.update_folder(id, |entry| entry.folder.missing -= 1);
                }
                Err(e @ Problem::Fatal(_)) => {
                    problem = Some(e);
                    break;
                }
                // Something that has gone wrong says more than that
                Err(e) => match problem {
                    None | Some(Problem::Changed) => problem = Some(e),
                    _ => {}
                },
            }
            if saved.elapsed() >= SAVE_INTERVAL {
                self.save_copy(copy).await?;
                saved = Instant::now();
            }
        }
        self.save_copy(copy).await?;
        problem.map_or(Ok(()), Err)
    }

    /// Store what we know about a copy, if there is anything new
    async fn save_copy(self: &Arc<Self>, copy: &mut Copy) -> Result<(), Problem> {
        if copy.is_saved {
            return Ok(());
        }
        let (shared, stored, still) = (self.clone(), copy.stored.clone(), copy.wanted.clone());
        let save = blocking(move || shared.folders.store.save(&stored, &still));
        save.await.map_err(storage_problem)?;
        copy.is_saved = true;
        Ok(())
    }

    /// Open the directory that has the copy, unless it is not there at the moment.
    /// Otherwise we would get everything again, and put it in the wrong place.
    async fn downloads_of(&self, copy: &mut Copy) -> Result<Arc<Downloads>, Problem> {
        let (dir, data_dir) = (copy.stored.dir.clone(), self.data_dir.clone());
        let is_there = blocking(move || {
            let is_there = Downloads::is_in(&dir);
            if is_there {
                check_dir(&dir, data_dir.path())?;
            }
            Ok(is_there)
        });
        let is_there = is_there.await;
        if !is_there.map_err(|e| Problem::Fatal(e.to_string()))? {
            copy.downloads = None;
            let error = "the folder is not there. If you have moved it, remove this one, and \
                         sync it again where it is now";
            return Err(Problem::Fatal(error.into()));
        }
        if let Some(downloads) = &copy.downloads {
            return Ok(downloads.clone());
        }
        let downloads = open_downloads(copy.stored.dir.clone()).await;
        let downloads = downloads.map_err(|e| Problem::Fatal(e.to_string()))?;
        copy.downloads = Some(downloads.clone());
        Ok(downloads)
    }

    /// Connect to the peer that shares a folder
    async fn reach(&self, addr: &Multiaddr) -> Result<PeerId, Problem> {
        let error = match self.network.connect_to_peer(addr.clone()).await {
            Ok(peer) => return Ok(peer),
            Err(e) => Problem::Fatal(e.to_string()),
        };
        // It may have another address by now
        let peer = peer_of(addr).filter(|_| addr.iter().count() > 1);
        let Some(peer) = peer else {
            return Err(error);
        };
        let addr = Protocol::P2p(peer).into();
        self.network.connect_to_peer(addr).await.map_err(|_| error)
    }

    /// Ask for the list of a folder, and get it unless we have it already
    async fn latest_listing(
        &self,
        peer: PeerId,
        copy: &mut Copy,
    ) -> Result<(Arc<Vec<Listed>>, usize), Problem> {
        let request = DataRequest::Folder(copy.stored.name.clone());
        let reply = self.network.request_data(peer, request).await;
        let (id, size) = match reply.map_err(|e| Problem::Fatal(e.to_string()))? {
            DataReply::Folder { listing, size } if size <= MAX_LISTING_SIZE => (listing, size),
            DataReply::Refused(reason) => return Err(Problem::File(printable(&reason))),
            DataReply::NotOffered => {
                let error = "the peer does not share this folder any more";
                return Err(Problem::Fatal(error.into()));
            }
            _ => return Err(Problem::Fatal("the peer sent a wrong reply".into())),
        };
        if let Some((latest, listed, unusable)) = &copy.listing
            && *latest == id
        {
            return Ok((listed.clone(), *unusable));
        }

        let listing = self.get_listing(peer, id, size).await?;
        let read = blocking(move || Ok(read_listing(&listing))).await;
        let Some((listed, unusable)) = read.map_err(storage_problem)? else {
            return Err(Problem::Fatal("the peer sent a wrong list".into()));
        };
        let listed = Arc::new(listed);
        copy.listing = Some((id, listed.clone(), unusable));
        Ok((listed, unusable))
    }

    async fn get_listing(
        &self,
        peer: PeerId,
        id: ContentId,
        size: u64,
    ) -> Result<Vec<u8>, FetchError> {
        let (network, mut bad) = (self.network.clone(), HashSet::new());
        let mut sources = Sources::new(network, id, vec![peer], &mut bad);
        let hashes = sources.hashes(|_| size).await?;
        let count = (0..).take_while(|index| hashes.chunk_size(*index).is_some());
        let mut chunks = Chunks::new(sources, count.collect());
        let mut listing = vec![0; size as usize];
        while let Some((index, chunk)) = chunks.next(&hashes, 0).await? {
            listing[index * CHUNK_SIZE..][..chunk.len()].copy_from_slice(&chunk);
        }
        Ok(listing)
    }

    /// Get a file, and put it in a copy. Returns where it is.
    async fn get_file(
        self: &Arc<Self>,
        id: u64,
        peer: PeerId,
        downloads: &Arc<Downloads>,
        file: &Listed,
        place: Place<'_>,
    ) -> Result<SourceFile, Problem> {
        // Never closed
        let _permit = self.folders.downloads.acquire().await;
        let failed = |e: io::Error| file_problem(&file.path, e);
        let fetch_failed = |e: FetchError| Problem::File(format!("{}: {e}", file.path));

        let (network, mut bad) = (self.network.clone(), HashSet::new());
        let mut sources = Sources::new(network, file.file, vec![peer], &mut bad);
        let hashes = match sources.hashes(|_| file.size).await {
            Ok(hashes) => hashes,
            Err(e) => return Err(self.check_peer(id, peer, fetch_failed(e)).await),
        };
        let downloads = downloads.clone();
        let open = blocking(move || PartialFile::open(downloads, hashes, |_| Ok(())));
        let (mut partial, missing) = open.await.map_err(failed)?;
        let missing_size = missing
            .iter()
            .map(|index| partial.hashes().chunk_size(*index));
        let mut done = file.size - missing_size.flatten().sum::<usize>() as u64;
        self.update_folder(id, |entry| entry.folder.done += done);

        let mut chunks = Chunks::new(sources, missing);
        loop {
            let (index, chunk) = match chunks.next(partial.hashes(), done).await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(e) => return Err(self.check_peer(id, peer, fetch_failed(e)).await),
            };
            let size = chunk.len() as u64;
            let write = blocking(move || partial.write(index, &chunk).map(|()| partial));
            partial = write.await.map_err(failed)?;
            done += size;
            self.update_folder(id, |entry| entry.folder.done += size);
        }

        let (dir, listed) = (place.path.to_path_buf(), file.clone());
        let (shared, wanted) = (self.clone(), place.wanted.clone());
        let finish = blocking(move || {
            // This goes on even if the task is stopped, so whoever does that waits
            let _placing = shared.folders.placing.read().unwrap();
            if wanted.strong_count() == 0 {
                return Err(io::Error::other("cancelled"));
            }
            // Getting the file can have taken long
            check_dir(&dir, shared.data_dir.path())?;
            let path = create_parents(&dir, &listed)?;
            partial.finish_at(path, place.replaced.as_ref())
        });
        finish.await.map_err(failed)
    }

    /// Find out if other files are going to fail as well, as the peer went away
    async fn check_peer(&self, id: u64, peer: PeerId, problem: Problem) -> Problem {
        let name = {
            let entries = self.folders.entries();
            let entry = entries.list.iter().find(|entry| entry.id == id);
            entry.map(|entry| entry.folder.name.clone())
        };
        let request = DataRequest::Folder(name.unwrap_or_default());
        match self.network.request_data(peer, request).await {
            Ok(DataReply::Folder { .. }) => problem,
            Ok(_) => Problem::Fatal("the peer does not share this folder any more".into()),
            Err(e) => Problem::Fatal(e.to_string()),
        }
    }
}

/// Removes a folder again unless it was added completely
struct Added(Option<(Arc<Shared>, u64, Stored, OwnedMutexGuard<()>)>);

impl Drop for Added {
    fn drop(&mut self) {
        let Some((shared, id, stored, changing)) = self.0.take() else {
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

impl From<FetchError> for Problem {
    fn from(error: FetchError) -> Self {
        Self::File(error.to_string())
    }
}

fn storage_problem(error: io::Error) -> Problem {
    Problem::Fatal(format!("failed to store files: {error}"))
}

fn file_problem(path: &str, error: io::Error) -> Problem {
    match error.kind() {
        io::ErrorKind::AlreadyExists => Problem::Changed,
        // It is the same for all others
        io::ErrorKind::StorageFull | io::ErrorKind::ReadOnlyFilesystem => storage_problem(error),
        _ => Problem::File(format!("{path}: {error}")),
    }
}

/// Returns whether we did not know this yet
fn remember(files: &mut Copies, file: &Listed, copied: Copied) -> bool {
    if files.get(&file.path) == Some(&copied) {
        return false;
    }
    files.insert(file.path.clone(), copied);
    true
}

fn contents_of(files: &Files) -> HashMap<ContentId, Arc<Source>> {
    let files = files.values();
    files.map(|file| (file.1.id(), file.clone())).collect()
}

/// Looking for changes must not keep the computer busy
fn interval_after(took: Duration) -> Duration {
    (20 * took).clamp(MIN_INTERVAL, MAX_INTERVAL)
}

fn peer_of(addr: &Multiaddr) -> Option<PeerId> {
    match addr.iter().last() {
        Some(Protocol::P2p(peer)) => Some(peer),
        _ => None,
    }
}
