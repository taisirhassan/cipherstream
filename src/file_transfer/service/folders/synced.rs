//! Keeps a copy of a folder that a peer shares up to date.

use super::super::super::fetch::{Chunks, FetchError, Sources};
use super::super::super::files::Downloads;
use super::super::super::folders::{
    Coming, Comparison, Contents, Copied, Copies, Listed, MAX_LISTING_SIZE, Stored, compare,
    find_gone, read_listing,
};
use super::super::{blocking, open_downloads};
use super::getting::{Getter, Missing, Problem};
use super::{FolderHandle, FolderState, MAX_INTERVAL, MIN_INTERVAL, check_dir, interval_after};
use crate::infrastructure::network::peer_id_of;
use crate::protocol::{CHUNK_SIZE, ContentId, DataReply, DataRequest, printable};
use futures::stream::StreamExt;
use libp2p::{Multiaddr, PeerId, multiaddr::Protocol};
use std::collections::HashSet;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::info;

/// How often to store what a copy has got so far. If the node is killed, the rest is
/// recognized by its contents.
const SAVE_INTERVAL: Duration = Duration::from_secs(5);

/// A copy of a folder, as its task knows it
pub(super) struct SyncedFolder {
    handle: FolderHandle,
    name: String,
    dir: PathBuf,
    /// Where the peer that shares it can be found, including its ID
    addr: Multiaddr,
    /// What we know about the files, and what is going to be there
    files: Arc<Copies>,
    coming: Arc<Coming>,
    /// Whether these are on the disk like this
    is_saved: bool,
    downloads: Option<Arc<Downloads>>,
    /// The last one that we got
    listing: Option<Listing>,
}

/// The list that the peer has made of its files
#[derive(Clone)]
struct Listing {
    id: ContentId,
    files: Arc<Vec<Listed>>,
    /// How many others there are that we cannot have
    unusable: usize,
}

/// How a copy compares to the list
#[derive(Default)]
struct Outcome {
    missing: Vec<Missing>,
    /// The size of the files that are there
    done: u64,
    /// How many files stay as our user has made them
    kept: usize,
    /// The first one, if there are files that cannot be compared
    problem: Option<Problem>,
}

impl SyncedFolder {
    /// `files` and `coming` as they are stored. `downloads` if the directory is open.
    pub(super) fn new(
        handle: FolderHandle,
        name: String,
        dir: PathBuf,
        addr: Multiaddr,
        files: Arc<Copies>,
        coming: Arc<Coming>,
        downloads: Option<Arc<Downloads>>,
    ) -> Self {
        Self {
            handle,
            name,
            dir,
            addr,
            files,
            coming,
            is_saved: true,
            downloads,
            listing: None,
        }
    }

    pub(super) async fn run(mut self) {
        let mut failures = 0;
        loop {
            let interval = match self.sync().await {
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
                    self.handle.set_state(FolderState::Failed(error));
                    interval
                }
            };
            self.handle.wait_to_check(interval).await;
        }
    }

    /// Bring the copy up to date. Returns how long it took to compare it.
    async fn sync(&mut self) -> Result<Duration, Problem> {
        let downloads = self.open_downloads().await?;
        let peer = self.reach().await?;
        let listing = self.latest_listing(peer).await?;

        let start = Instant::now();
        let Outcome {
            missing,
            done,
            kept,
            problem,
        } = self.compare(&listing.files).await?;
        self.handle.update(|entry| {
            let folder = &mut entry.folder;
            folder.files = listing.files.len();
            folder.size = listing.files.iter().map(|file| file.size).sum();
            (folder.missing, folder.done, folder.kept) = (missing.len(), done, kept);
            folder.skipped = listing.unusable;
            if !missing.is_empty() {
                folder.state = FolderState::Syncing;
            }
        });
        let took = start.elapsed();
        // Before any of it is there. Otherwise it could seem to be from our user later.
        self.save().await?;

        let needed: HashSet<_> = missing.iter().map(|missing| missing.file.file).collect();
        let ours = downloads.clone();
        // If this fails, they only take up some space
        let _ = blocking(move || ours.discard_others(&needed)).await;
        self.get_missing(peer, downloads, missing).await?;
        if let Some(problem) = problem {
            return Err(problem);
        }
        self.handle.set_state(FolderState::Ready);
        Ok(took)
    }

    /// Compare the copy to the list, and remember what we find out
    async fn compare(&mut self, listed: &Arc<Vec<Listed>>) -> Result<Outcome, Problem> {
        let (dir, listing) = (self.dir.clone(), listed.clone());
        let (known, expected) = (self.files.clone(), self.coming.clone());
        let wanted = self.handle.wanted.clone();
        let compared = blocking(move || {
            let is_wanted = || wanted.strong_count() > 0;
            let compare = |file: &Listed| {
                let (known, coming) = (known.get(&file.path), expected.get(&file.path));
                compare(&dir, file, known, coming, is_wanted)
            };
            let compared: Vec<_> = listing.iter().map(compare).collect();
            let gone = find_gone(&dir, &listing, known.keys().chain(expected.keys()));
            Ok((compared, gone))
        });
        let (compared, gone) = compared.await.map_err(Problem::of_storage)?;

        let mut outcome = Outcome::default();
        let mut coming = Coming::clone(&self.coming);
        for (file, comparison) in listed.iter().zip(compared) {
            if comparison.is_ok() {
                coming.remove(&file.path);
            }
            let mut miss = |replaced| {
                let file = file.clone();
                outcome.missing.push(Missing { file, replaced });
            };
            match comparison {
                Ok(Comparison::Same(copied)) => {
                    outcome.done += file.size;
                    self.remember(&file.path, copied);
                }
                Ok(Comparison::Missing) => miss(None),
                Ok(Comparison::Outdated(copied)) => {
                    miss(Some(copied.source().clone()));
                    self.remember(&file.path, copied);
                }
                Ok(Comparison::Kept(copied)) => {
                    outcome.kept += 1;
                    if let Some(copied) = copied {
                        self.remember(&file.path, copied);
                    }
                }
                Err(e) => {
                    let problem = Problem::File(format!("{}: {e}", file.path));
                    outcome.problem.get_or_insert(problem);
                }
            }
        }
        // The rest stays, as some may only be missing in the list while they are being
        // changed
        for path in &gone {
            coming.remove(path);
            self.forget(path);
        }
        let missing = outcome.missing.iter().map(|missing| &missing.file);
        coming.extend(missing.map(|file| (file.path.clone(), file.clone())));
        if *self.coming != coming {
            self.coming = Arc::new(coming);
            self.is_saved = false;
        }
        Ok(outcome)
    }

    fn remember(&mut self, path: &str, copied: Copied) {
        if self.files.get(path) != Some(&copied) {
            Arc::make_mut(&mut self.files).insert(path.into(), copied);
            self.is_saved = false;
        }
    }

    fn forget(&mut self, path: &str) {
        if self.files.contains_key(path) {
            Arc::make_mut(&mut self.files).remove(path);
            self.is_saved = false;
        }
    }

    /// Get files, and remember those that we have
    async fn get_missing(
        &mut self,
        peer: PeerId,
        downloads: Arc<Downloads>,
        missing: Vec<Missing>,
    ) -> Result<(), Problem> {
        let getter = Getter {
            handle: self.handle.clone(),
            name: self.name.clone(),
            dir: self.dir.clone(),
            peer,
            downloads,
        };
        let mut results = pin!(getter.get_all(missing));
        let mut problem = None;
        let mut saved = Instant::now();
        while let Some((file, result)) = results.next().await {
            match result {
                Ok(source) => {
                    self.remember(&file.path, Copied::new(source, file.file));
                    self.handle.update(|entry| entry.folder.missing -= 1);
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
                self.save().await?;
                saved = Instant::now();
            }
        }
        self.save().await?;
        problem.map_or(Ok(()), Err)
    }

    /// Store what we know about the copy, if there is anything new
    async fn save(&mut self) -> Result<(), Problem> {
        if self.is_saved {
            return Ok(());
        }
        let stored = Stored {
            name: self.name.clone(),
            dir: self.dir.clone(),
            contents: Contents::Copy {
                addr: self.addr.clone(),
                files: self.files.clone(),
                coming: self.coming.clone(),
            },
        };
        let saved = self.handle.save(stored).await;
        saved.map_err(Problem::of_storage)?;
        self.is_saved = true;
        Ok(())
    }

    /// Open the directory that has the copy, unless it is not there at the moment.
    /// Otherwise we would get everything again, and put it in the wrong place.
    async fn open_downloads(&mut self) -> Result<Arc<Downloads>, Problem> {
        let (dir, data_dir) = (self.dir.clone(), self.handle.shared.data_dir.clone());
        let is_there = blocking(move || {
            let is_there = Downloads::is_in(&dir);
            if is_there {
                check_dir(&dir, data_dir.path())?;
            }
            Ok(is_there)
        });
        let is_there = is_there.await;
        if !is_there.map_err(|e| Problem::Fatal(e.to_string()))? {
            self.downloads = None;
            let error = "the folder is not there. If you have moved it, remove this one, and \
                         sync it again where it is now";
            return Err(Problem::Fatal(error.into()));
        }
        if let Some(downloads) = &self.downloads {
            return Ok(downloads.clone());
        }
        let downloads = open_downloads(self.dir.clone()).await;
        let downloads = downloads.map_err(|e| Problem::Fatal(e.to_string()))?;
        self.downloads = Some(downloads.clone());
        Ok(downloads)
    }

    /// Connect to the peer that shares the folder
    async fn reach(&self) -> Result<PeerId, Problem> {
        let network = &self.handle.shared.network;
        let error = match network.connect_to_peer(self.addr.clone()).await {
            Ok(peer) => return Ok(peer),
            Err(e) => Problem::Fatal(e.to_string()),
        };
        // It may have another address by now
        let peer = peer_id_of(&self.addr).filter(|_| self.addr.iter().count() > 1);
        let Some(peer) = peer else {
            return Err(error);
        };
        let addr = Protocol::P2p(peer).into();
        network.connect_to_peer(addr).await.map_err(|_| error)
    }

    /// Ask for the list of the folder, and get it unless we have it already
    async fn latest_listing(&mut self, peer: PeerId) -> Result<Listing, Problem> {
        let request = DataRequest::Folder(self.name.clone());
        let network = &self.handle.shared.network;
        let reply = network.request_data(peer, request).await;
        let (id, size) = match reply.map_err(|e| Problem::Fatal(e.to_string()))? {
            DataReply::Folder { listing, size } if size <= MAX_LISTING_SIZE => (listing, size),
            DataReply::Refused(reason) => return Err(Problem::File(printable(&reason))),
            DataReply::NotOffered => {
                let error = "the peer does not share this folder any more";
                return Err(Problem::Fatal(error.into()));
            }
            _ => return Err(Problem::Fatal("the peer sent a wrong reply".into())),
        };
        if let Some(latest) = self.listing.as_ref().filter(|latest| latest.id == id) {
            return Ok(latest.clone());
        }

        let listing = self.fetch_listing(peer, id, size).await?;
        let read = blocking(move || Ok(read_listing(&listing))).await;
        let Some((files, unusable)) = read.map_err(Problem::of_storage)? else {
            return Err(Problem::Fatal("the peer sent a wrong list".into()));
        };
        let listing = Listing {
            id,
            files: Arc::new(files),
            unusable,
        };
        self.listing = Some(listing.clone());
        Ok(listing)
    }

    async fn fetch_listing(
        &self,
        peer: PeerId,
        id: ContentId,
        size: u64,
    ) -> Result<Vec<u8>, FetchError> {
        let (network, mut bad) = (self.handle.shared.network.clone(), HashSet::new());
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
}
