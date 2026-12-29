//! Sharing files with everybody, and getting the ones that others share.
//!
//! Which files there are is only known to the peers that share them, so we ask
//! those that we are connected to. A file can be had from all peers that share the
//! same contents, whatever they call it.

use super::super::fetch::Sources;
use super::super::files::{ChunkHashes, SourceFile, check_name, printable};
use super::super::index::{IndexedFile, SharedFile};
use super::super::types::{ContentId, DataReply, DataRequest, MAX_RESULTS, Offer, Query};
use super::{
    Direction, Events, Failure, Incoming, Retries, Shared, TOO_LONG, Transfer, TransferState,
    Transfers, blocking,
};
use crate::core::traits::DomainResult;
use crate::infrastructure::network::parse_peer;
use futures::future::join_all;
use libp2p::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::debug;

/// How long to wait for the answer of a peer, including to connect to it
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// How often to look for more peers that have a file while we are getting it
const SEARCH_INTERVAL: Duration = Duration::from_secs(30);

/// How many files a search finds at most, so that they fit into one reply to a
/// command
pub const MAX_FOUND: usize = 10_000;

/// A file that we share
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnFile {
    /// The ID that others need to get it
    pub file: String,
    pub name: String,
    pub size: u64,
    pub publisher: String,
    pub path: String,
    /// Otherwise it was changed or removed, so nobody can get it
    pub available: bool,
}

/// A file that other peers share
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FoundFile {
    /// The ID that is needed to get it
    pub file: String,
    pub name: String,
    pub size: u64,
    /// Who has published it under this name, which is certain
    pub publisher: String,
    /// How many peers have a file with these contents
    pub peers: usize,
}

/// What a peer says about a file that it shares, after we have verified who has
/// published it
#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Verified {
    pub(super) details: SharedFile,
    publisher: PeerId,
}

/// A file that our user has asked for
pub(super) struct Wanted {
    /// The peers that have it. They can be wrong about its size.
    found: HashMap<PeerId, Verified>,
    /// The right details and hashes, as soon as we have got them
    pub(super) confirmed: Option<(SharedFile, ChunkHashes)>,
    /// Other peers to ask than those that we are connected to
    pub(super) from: Vec<Multiaddr>,
    /// Those whose data was not usable, so that they are not asked again
    pub(super) bad: HashSet<PeerId>,
    /// Share it as soon as we have it
    share: bool,
    pub(super) retries: Retries,
    /// When we last began to look for peers, or to get something from them, or got it
    pub(super) started: Instant,
}

impl OwnFile {
    fn new(file: &IndexedFile) -> Self {
        let IndexedFile { details, source } = file;
        // The index only has files with one
        let publisher = details.publisher().map(|peer| peer.to_string());
        Self {
            file: details.file.to_hex(),
            name: details.name.clone(),
            size: details.size,
            publisher: publisher.unwrap_or_default(),
            path: source.0.path().display().to_string(),
            available: source.0.is_current(),
        }
    }
}

/// The paths by which a file can be listed that our user means by `path`. First
/// without following a link, as it can lead to another file by now.
fn listed_as(path: &Path) -> io::Result<Vec<PathBuf>> {
    let path = std::path::absolute(path)?;
    let in_directory = || {
        let directory = fs::canonicalize(path.parent()?).ok()?;
        Some(directory.join(path.file_name()?))
    };
    let resolved = [in_directory(), fs::canonicalize(&path).ok()];
    let resolved: Vec<_> = resolved.into_iter().flatten().collect();
    Ok([vec![path], resolved].concat())
}

impl Transfers {
    /// Share a file with everybody who connects to us, until it is changed or
    /// removed. If this is dropped before it returns, the file is not shared,
    /// unless that has happened just then.
    pub async fn share(&self, path: PathBuf) -> DomainResult<OwnFile> {
        if path.to_str().is_none() {
            return Err("The path is not valid Unicode".into());
        }
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.ok_or("The path does not lead to a file")?.to_string();
        let failed = |e: io::Error| format!("Cannot share {}: {e}", printable(&name));
        check_name(&name).map_err(|e| failed(io::Error::other(e)))?;

        // Reading a large file takes long, so end that if nobody waits for it
        let waiting = Arc::new(());
        let waiting_for = Arc::downgrade(&waiting);
        let is_waiting = move || waiting_for.strong_count() > 0;
        let (shared, file_name) = (self.shared.clone(), name.clone());
        let share = blocking(move || {
            let source = SourceFile::new(fs::canonicalize(path)?)?;
            let hashes = source.hash(|_| match is_waiting() {
                true => Ok(()),
                false => Err(io::Error::other("cancelled")),
            })?;
            let key = shared.data_dir.identity().map_err(io::Error::other)?;
            let file = IndexedFile {
                details: SharedFile::new(&key, hashes.id(), file_name, hashes.size())?,
                source: Arc::new((source, hashes)),
            };
            let own = OwnFile::new(&file);
            shared.index.add(file, is_waiting)?;
            Ok(own)
        });
        Ok(share.await.map_err(failed)?)
    }

    /// Stop sharing a file, given by its ID or its path. Whoever is just getting it
    /// has to get the rest from somebody else.
    pub async fn unshare(&self, file: &str) -> DomainResult<OwnFile> {
        let (index, wanted) = (self.shared.index.clone(), file.to_string());
        let remove = blocking(move || {
            if let Some(id) = ContentId::from_hex(&wanted) {
                return index.remove(|file| file.details.file == id);
            }
            for path in listed_as(Path::new(&wanted))? {
                let removed = index.remove(|file| file.source.0.path() == path)?;
                if removed.is_some() {
                    return Ok(removed);
                }
            }
            Ok(None)
        });
        let removed = remove.await?;
        let removed = removed.ok_or_else(|| format!("{file} is not shared"))?;
        Ok(blocking(move || Ok(OwnFile::new(&removed))).await?)
    }

    /// The files that we share, sorted by name
    pub async fn shared(&self) -> DomainResult<Vec<OwnFile>> {
        let index = self.shared.index.clone();
        let list = move || Ok(index.list().iter().map(|file| OwnFile::new(file)).collect());
        Ok(blocking(list).await?)
    }

    /// Find files that other peers share: those that we are connected to, or that
    /// are on the local network, or `from`. Fails if one of the latter cannot be
    /// reached. Returns no more than [`MAX_FOUND`], sorted by name.
    pub async fn search(&self, query: Query, from: &[Multiaddr]) -> DomainResult<Vec<FoundFile>> {
        let found = self.shared.search(&query, from).await?;
        let mut names: BTreeMap<_, &SharedFile> = BTreeMap::new();
        let mut peers: HashMap<ContentId, usize> = HashMap::new();
        // There is only one of each file from a peer
        for Verified { details, publisher } in found.values().flatten() {
            let publisher = publisher.to_string();
            names.insert((&details.name, details.file.to_hex(), publisher), details);
            *peers.entry(details.file).or_default() += 1;
        }
        let found = names.into_iter().take(MAX_FOUND);
        let found = found.map(|((name, id, publisher), details)| FoundFile {
            file: id,
            name: name.clone(),
            size: details.size,
            publisher,
            peers: peers[&details.file],
        });
        Ok(found.collect())
    }

    /// Start to get a file from all peers that share it, and then share it as well
    /// if that is wanted. Returns the ID of the transfer once there is such a peer.
    pub async fn get_shared(
        &self,
        file: ContentId,
        from: Vec<Multiaddr>,
        share: bool,
    ) -> DomainResult<u64> {
        if let Some(own) = self.shared.index.get(file) {
            let own = blocking(move || Ok(OwnFile::new(&own))).await?;
            if own.available {
                return Err(format!("You have this file already: {}", own.path).into());
            }
        }
        let found = self.shared.search(&Query::File(file), &from).await?;
        let found = only_file(found);
        // Not certain yet, see `confirm`
        let Verified { details, publisher } = most_common(found.values())
            .ok_or("None of the peers that we are connected to shares this file")?;

        let peers: Vec<_> = found.keys().copied().collect();
        let local = self.shared.network.local_peer_id();
        let transfer = Transfer {
            id: 0,
            direction: Direction::Receiving,
            peer: publisher.to_string(),
            sources: Some(peers.len()),
            name: details.name.clone(),
            size: details.size,
            done: 0,
            state: TransferState::Waiting,
            path: None,
        };
        let offer = Offer {
            id: uuid::Uuid::new_v4().as_u128(),
            file,
            name: details.name.clone(),
            size: details.size,
        };
        let mut entries = self.shared.entries();
        let same = entries
            .by_id
            .values()
            .find(|entry| entry.is_receiving() && entry.file == Some(file));
        if let Some(entry) = same {
            let id = entry.transfer.id;
            return Err(format!("This file is being received already, as transfer {id}").into());
        }
        let id = entries
            .add(transfer, local, offer.id)
            .map_err(|e| format!("Failed to store the transfer: {e}"))?;
        let (events_tx, events) = mpsc::unbounded_channel();
        let entry = entries.get(id)?;
        entry.file = Some(file);
        entry.events = Some(events_tx);
        let incoming = Incoming {
            id,
            peers,
            offer,
            channel: None,
            wanted: Some(Wanted {
                found,
                confirmed: None,
                from,
                bad: HashSet::new(),
                share,
                retries: Retries::default(),
                started: Instant::now(),
            }),
            events: Events(events),
        };
        let accepted = true;
        entries.spawn(id, self.shared.clone().receive(incoming, accepted));
        drop(entries);
        self.shared.notify();
        Ok(id)
    }
}

/// What most peers say about a file. They can have different names for it.
fn most_common<'a>(files: impl Iterator<Item = &'a Verified>) -> Option<Verified> {
    let mut counts: HashMap<&Verified, usize> = HashMap::new();
    for file in files {
        *counts.entry(file).or_default() += 1;
    }
    let key = |(file, count): &(&Verified, usize)| (*count, file.details.name.clone());
    let (file, _) = counts.into_iter().max_by_key(key)?;
    Some(file.clone())
}

/// What a search for one file has found. Each peer has only one with the same
/// contents.
fn only_file(found: Found) -> HashMap<PeerId, Verified> {
    let files = found.into_iter();
    let files = files.filter_map(|(peer, mut files)| Some((peer, files.pop()?)));
    files.collect()
}

/// The files that peers share
type Found = HashMap<PeerId, Vec<Verified>>;

impl Shared {
    /// Ask all peers that we know which files they share. Those that are not valid,
    /// or that a peer repeats, are left out. Fails if a peer of `from` cannot be
    /// asked.
    async fn search(&self, query: &Query, from: &[Multiaddr]) -> DomainResult<Found> {
        let known = self.network.peers().await?;
        let known = known.iter().filter(|peer| peer.cipherstream || peer.local);
        let known = known.filter_map(|peer| parse_peer(&peer.id).ok());
        let known = join_all(known.map(|addr| self.ask(addr, query)));
        let from = join_all(from.iter().map(|addr| async move {
            let reply = self.ask(addr.clone(), query).await;
            reply.map_err(|e| format!("Failed to ask {addr}: {e}"))
        }));
        let (known, from) = tokio::join!(known, from);

        let mut found = HashMap::new();
        for reply in from {
            found.extend([reply?]);
        }
        for reply in known {
            match reply {
                Ok(reply) => found.extend([reply]),
                // It may have gone away, or run something else
                Err(e) => debug!("A peer did not answer a search: {e}"),
            }
        }
        Ok(found)
    }

    async fn ask(&self, addr: Multiaddr, query: &Query) -> DomainResult<(PeerId, Vec<Verified>)> {
        let ask = async {
            let peer = self.network.connect_to_peer(addr).await?;
            let request = DataRequest::Search(query.clone());
            match self.network.request_data(peer, request).await? {
                DataReply::Files(files) => Ok((peer, files)),
                DataReply::Refused(reason) => Err(printable(&reason).into()),
                _ => Err("the peer sent a wrong reply".into()),
            }
        };
        let reply: DomainResult<_> = tokio::time::timeout(SEARCH_TIMEOUT, ask)
            .await
            .map_err(|_| "the peer did not answer in time")?;
        let (peer, mut files) = reply?;
        let query = query.clone();
        // Verifying many signatures takes a moment
        let files = blocking(move || {
            files.truncate(MAX_RESULTS);
            files.retain(|details| details.matches(&query));
            let verified = files.into_iter().filter_map(|details| {
                let publisher = details.publisher()?;
                Some(Verified { details, publisher })
            });
            let mut seen = HashSet::new();
            let unique = verified.filter(|file| seen.insert(file.details.file));
            Ok(unique.collect())
        });
        Ok((peer, files.await?))
    }

    /// The peers that share a file and can be reached
    async fn peers_with(&self, file: ContentId, from: &[Multiaddr]) -> HashMap<PeerId, Verified> {
        let query = Query::File(file);
        let known = self.search(&query, &[]);
        let from = join_all(from.iter().map(|addr| self.ask(addr.clone(), &query)));
        let (known, from) = tokio::join!(known, from);
        let mut found = known.unwrap_or_default();
        found.extend(from.into_iter().flatten());
        only_file(found)
    }

    /// Look for more peers after a while, including `from`
    pub(super) async fn more_peers(
        &self,
        file: ContentId,
        from: &[Multiaddr],
    ) -> HashMap<PeerId, Verified> {
        tokio::time::sleep(SEARCH_INTERVAL).await;
        self.peers_with(file, from).await
    }

    /// Get the hashes of a file that our user has asked for, and with that find out
    /// which peers are right about its size. This does nothing if we have them.
    pub(super) async fn confirm(&self, incoming: &mut Incoming) -> Result<(), Failure> {
        let Some(wanted) = &mut incoming.wanted else {
            return Ok(());
        };
        wanted.started = Instant::now();
        if wanted.confirmed.is_some() {
            return Ok(());
        }
        let (offer, found) = (&mut incoming.offer, &wanted.found);
        let peers = found.keys().copied().collect();
        let mut sources = Sources::new(self.network.clone(), offer.file, peers, &mut wanted.bad);
        let hashes = sources.hashes(|peer| found[peer].details.size);
        let hashes = tokio::time::timeout(wanted.retries.remaining(), hashes);
        let hashes = incoming.events.or(hashes).await?;
        let hashes = hashes.map_err(|_| Failure::Interrupted(TOO_LONG.into()))??;

        incoming.peers = sources.peers().to_vec();
        let is_right = |peer: &PeerId| found[peer].details.size == hashes.size();
        incoming.peers.retain(is_right);
        let files = incoming.peers.iter().map(|peer| &found[peer]);
        // There is at least the peer that has sent the hashes
        let Some(Verified { details, publisher }) = most_common(files) else {
            return Err(Failure::Interrupted("no peer has the file".into()));
        };
        (offer.name, offer.size) = (details.name.clone(), details.size);
        self.update(incoming.id, |transfer| {
            transfer.name = details.name.clone();
            transfer.size = details.size;
            transfer.peer = publisher.to_string();
        });
        wanted.confirmed = Some((details, hashes));
        // There is still nothing of the file itself
        wanted.retries.wasted += wanted.started.elapsed();
        Ok(())
    }

    /// Wait until there are peers again that share a file
    pub(super) async fn find_other_peers(
        &self,
        incoming: &mut Incoming,
        error: String,
    ) -> Result<(), Failure> {
        let Some(wanted) = &mut incoming.wanted else {
            return Err(Failure::Interrupted(error));
        };
        let mut done = 0;
        self.update(incoming.id, |transfer| {
            done = transfer.done;
            transfer.sources = Some(0);
            transfer.state = TransferState::Interrupted;
        });
        loop {
            let Some(delay) = wanted.retries.next(done, wanted.started.elapsed()) else {
                let error = format!("{error}. To continue, get the file again");
                return Err(Failure::Interrupted(error));
            };
            incoming.events.or(tokio::time::sleep(delay)).await?;
            wanted.started = Instant::now();
            let search = self.peers_with(incoming.offer.file, &wanted.from);
            let mut found = incoming.events.or(search).await?;
            let size = wanted.confirmed.as_ref().map(|(details, _)| details.size);
            found.retain(|peer, file| {
                !wanted.bad.contains(peer) && size.is_none_or(|size| file.details.size == size)
            });
            if !found.is_empty() {
                incoming.peers = found.keys().copied().collect();
                wanted.found = found;
                // Finding a peer is of no use yet
                wanted.retries.wasted += wanted.started.elapsed();
                return Ok(());
            }
        }
    }

    /// Share a file that we just got, if our user wants that
    pub(super) async fn share_received(&self, wanted: Wanted, path: PathBuf) -> io::Result<()> {
        let (true, Some(confirmed)) = (wanted.share, wanted.confirmed) else {
            return Ok(());
        };
        // Passes on who has published it
        let (index, (details, hashes)) = (self.index.clone(), confirmed);
        let add = move || {
            let source = SourceFile::new(fs::canonicalize(path)?)?;
            let source = Arc::new((source, hashes));
            index.add(IndexedFile { details, source }, || true)
        };
        blocking(add).await
    }
}
