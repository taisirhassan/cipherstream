//! Hands out what other peers request: what we have offered to them, and what we
//! share with everybody.

use super::super::files::{ChunkHashes, SourceFile};
use super::{Shared, blocking};
use crate::protocol::{ContentId, DataReply, DataRequest};
use libp2p::PeerId;
use std::sync::Arc;

impl Shared {
    pub(super) async fn answer_request(&self, peer: PeerId, request: DataRequest) -> DataReply {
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
}
