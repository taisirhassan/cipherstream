//! Finding out which files other peers share.
//!
//! Only the peers that share files know about them, so we ask those that we are
//! connected to.

use super::{Shared, Transfers, blocking};
use crate::core::DomainResult;
use crate::infrastructure::network::parse_peer;
use crate::protocol::{
    ContentId, DataReply, DataRequest, MAX_RESULTS, Query, SharedFile, printable,
};
use futures::future::join_all;
use libp2p::{Multiaddr, PeerId};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;
use tracing::debug;

/// How long to wait for the answer of a peer, including to connect to it
const SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// How many files a search finds at most, so that they fit into one reply to a
/// command
pub const MAX_FOUND: usize = 10_000;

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
    pub(super) publisher: PeerId,
}

/// The files that peers share
type Found = HashMap<PeerId, Vec<Verified>>;

/// The peers that share one file, and what they say about it
pub(super) type FoundPeers = HashMap<PeerId, Verified>;

impl Transfers {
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
}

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

    /// The peers that share a file. Fails if a peer of `from` cannot be asked.
    pub(super) async fn find_file(
        &self,
        file: ContentId,
        from: &[Multiaddr],
    ) -> DomainResult<FoundPeers> {
        Ok(only_file(self.search(&Query::File(file), from).await?))
    }

    /// The peers that share a file and can be reached
    pub(super) async fn peers_with(&self, file: ContentId, from: &[Multiaddr]) -> FoundPeers {
        let query = Query::File(file);
        let known = self.search(&query, &[]);
        let from = join_all(from.iter().map(|addr| self.ask(addr.clone(), &query)));
        let (known, from) = tokio::join!(known, from);
        let mut found = known.unwrap_or_default();
        found.extend(from.into_iter().flatten());
        only_file(found)
    }
}

/// What a search for one file has found. Each peer has only one with the same
/// contents.
fn only_file(found: Found) -> FoundPeers {
    let files = found.into_iter();
    let files = files.filter_map(|(peer, mut files)| Some((peer, files.pop()?)));
    files.collect()
}

/// What most peers say about a file. They can have different names for it.
pub(super) fn most_common<'a>(files: impl Iterator<Item = &'a Verified>) -> Option<Verified> {
    let mut counts: HashMap<&Verified, usize> = HashMap::new();
    for file in files {
        *counts.entry(file).or_default() += 1;
    }
    let key = |(file, count): &(&Verified, usize)| (*count, file.details.name.clone());
    let (file, _) = counts.into_iter().max_by_key(key)?;
    Some(file.clone())
}
