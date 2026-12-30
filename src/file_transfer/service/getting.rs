//! Getting a file that others share, because our user has asked for it.
//!
//! It comes from all peers that share the same contents, whatever they call it.
//! This is about finding and choosing those; the rest is the same as for a file
//! that a peer has offered, see `receiving`.

use super::super::access::Access;
use super::super::fetch::Sources;
use super::super::files::{ChunkHashes, SourceFile};
use super::super::index::IndexedFile;
use super::super::transfer::{Direction, Transfer, TransferState};
use super::receiving::{Events, Failure, Incoming, TOO_LONG};
use super::retries::Retries;
use super::search::{FoundPeers, Verified, most_common};
use super::sharing::OwnFile;
use super::{Shared, Transfers, blocking};
use crate::core::DomainResult;
use crate::protocol::{ContentId, Offer, SharedFile};
use libp2p::{Multiaddr, PeerId};
use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// How often to look for more peers that have a file while we are getting it
const SEARCH_INTERVAL: Duration = Duration::from_secs(30);

/// A file that our user has asked for
pub(super) struct Wanted {
    /// The peers that have it. They can be wrong about its size.
    found: FoundPeers,
    /// The right details and hashes, as soon as we have got them
    confirmed: Option<(SharedFile, ChunkHashes)>,
    /// Other peers to ask than those that we are connected to
    pub(super) from: Vec<Multiaddr>,
    /// Those whose data was not usable, so that they are not asked again
    pub(super) bad: HashSet<PeerId>,
    /// With whom to share it as soon as we have it
    share: Option<Access>,
    pub(super) retries: Retries,
    /// When we last began to look for peers, or to get something from them, or got it
    pub(super) started: Instant,
}

impl Transfers {
    /// Start to get a file from all peers that share it with us, and then share it with
    /// whoever `share` allows. Returns the ID of the transfer once there is such a peer.
    pub async fn get_shared(
        &self,
        file: ContentId,
        from: Vec<Multiaddr>,
        share: Option<Access>,
    ) -> DomainResult<u64> {
        if let Some(own) = self.shared.index.get(file) {
            let own = blocking(move || Ok(OwnFile::new(&own))).await?;
            if own.available {
                return Err(format!("You have this file already: {}", own.path).into());
            }
        }
        let found = self.shared.find_file(file, &from).await?;
        // Not certain yet, see `confirm`
        let Verified { details, publisher } = most_common(found.values())
            .ok_or("None of the peers that we are connected to shares this file with us")?;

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
            shared: self.shared.clone(),
        };
        let accepted = true;
        entries.spawn(id, incoming.receive(accepted));
        drop(entries);
        self.shared.notify();
        Ok(id)
    }
}

impl Shared {
    /// Look for more peers after a while, including `from`
    pub(super) async fn more_peers(&self, file: ContentId, from: &[Multiaddr]) -> FoundPeers {
        tokio::time::sleep(SEARCH_INTERVAL).await;
        self.peers_with(file, from).await
    }
}

impl Incoming {
    /// Get the hashes of a file that our user has asked for, and with that find out
    /// which peers are right about its size. Returns nothing if it was offered.
    pub(super) async fn confirm(&mut self) -> Result<Option<ChunkHashes>, Failure> {
        let Some(wanted) = &mut self.wanted else {
            return Ok(None);
        };
        wanted.started = Instant::now();
        if let Some((_, hashes)) = &wanted.confirmed {
            return Ok(Some(hashes.clone()));
        }
        let (offer, found) = (&mut self.offer, &wanted.found);
        let network = self.shared.network.clone();
        let peers = found.keys().copied().collect();
        let mut sources = Sources::new(network, offer.file, peers, &mut wanted.bad);
        let hashes = sources.hashes(|peer| found[peer].details.size);
        let hashes = tokio::time::timeout(wanted.retries.remaining(), hashes);
        let hashes = self.events.or(hashes).await?;
        let hashes = hashes.map_err(|_| Failure::Interrupted(TOO_LONG.into()))??;

        self.peers = sources.peers().to_vec();
        let is_right = |peer: &PeerId| found[peer].details.size == hashes.size();
        self.peers.retain(is_right);
        let files = self.peers.iter().map(|peer| &found[peer]);
        // There is at least the peer that has sent the hashes
        let Some(Verified { details, publisher }) = most_common(files) else {
            return Err(Failure::Interrupted("no peer has the file".into()));
        };
        (offer.name, offer.size) = (details.name.clone(), details.size);
        self.shared.update(self.id, |transfer| {
            transfer.name = details.name.clone();
            transfer.size = details.size;
            transfer.peer = publisher.to_string();
        });
        // There is still nothing of the file itself
        wanted.retries.wasted += wanted.started.elapsed();
        wanted.confirmed = Some((details, hashes.clone()));
        Ok(Some(hashes))
    }

    /// Wait until there are peers again that share the file. Fails with `error` if
    /// nobody else can have it, or if that takes too long.
    pub(super) async fn find_other_peers(&mut self, error: String) -> Result<(), Failure> {
        let Some(wanted) = &mut self.wanted else {
            return Err(Failure::Interrupted(error));
        };
        let mut done = 0;
        self.shared.update(self.id, |transfer| {
            done = transfer.done;
            transfer.sources = Some(0);
            transfer.state = TransferState::Interrupted;
        });
        loop {
            let Some(delay) = wanted.retries.next(done, wanted.started.elapsed()) else {
                let error = format!("{error}. To continue, get the file again");
                return Err(Failure::Interrupted(error));
            };
            self.events.or(tokio::time::sleep(delay)).await?;
            wanted.started = Instant::now();
            let search = self.shared.peers_with(self.offer.file, &wanted.from);
            let mut found = self.events.or(search).await?;
            let size = wanted.confirmed.as_ref().map(|(details, _)| details.size);
            found.retain(|peer, file| {
                !wanted.bad.contains(peer) && size.is_none_or(|size| file.details.size == size)
            });
            if !found.is_empty() {
                self.peers = found.keys().copied().collect();
                wanted.found = found;
                // Finding a peer is of no use yet
                wanted.retries.wasted += wanted.started.elapsed();
                return Ok(());
            }
        }
    }

    /// Share the file that we just got, if our user wants that
    pub(super) async fn share_received(&mut self, path: PathBuf) -> io::Result<()> {
        let Some(Wanted {
            share: Some(access),
            confirmed: Some((details, hashes)),
            ..
        }) = self.wanted.take()
        else {
            return Ok(());
        };
        let index = self.shared.index.clone();
        let add = move || {
            let source = SourceFile::new(fs::canonicalize(path)?)?;
            let source = Arc::new((source, hashes));
            // Passes on who has published it
            let file = IndexedFile {
                details,
                source,
                access,
            };
            index.add(file, || true)
        };
        blocking(add).await
    }
}
