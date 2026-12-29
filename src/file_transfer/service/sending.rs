//! Offers files to peers. What they request then is in `answering`.

use super::super::files::{ChunkHashes, SourceFile};
use super::super::transfer::TransferState;
use super::entries::Entry;
use super::retries::Retries;
use super::{Shared, blocking};
use crate::infrastructure::network::RequestError;
use crate::protocol::{Offer, OfferReply, printable};
use libp2p::{Multiaddr, PeerId};
use std::sync::Arc;
use tokio::time::Instant;
use tracing::info;

/// What the task that sends a file works with
pub(super) struct Outgoing {
    pub(super) shared: Arc<Shared>,
    pub(super) id: u64,
    pub(super) peer: PeerId,
    pub(super) addr: Multiaddr,
}

impl Outgoing {
    pub(super) async fn send(self, source: SourceFile) {
        let state = match self.try_send(source).await {
            Ok(()) => TransferState::Done,
            Err(state) => state,
        };
        if let Some(entry) = self.shared.entries().by_id.get_mut(&self.id) {
            entry.source = None;
        }
        self.shared.update(self.id, |transfer| {
            if state == TransferState::Done {
                transfer.done = transfer.size;
            }
            info!("Sending {} has ended: {state:?}", transfer.name);
            transfer.state = state;
        });
    }

    async fn try_send(&self, source: SourceFile) -> Result<(), TransferState> {
        let (shared, id) = (&self.shared, self.id);
        // Before hashing, so that the hashes of those that wait take up no memory
        let _slot = shared.take_slot(id).await;
        let progress = shared.progress(id);
        let source = blocking(move || {
            let hashes = source.hash(progress)?;
            Ok((source, hashes))
        });
        let source = source
            .await
            .map_err(|e| TransferState::Failed(format!("Failed to read the file: {e}")))?;
        shared.update(id, |transfer| {
            transfer.done = 0;
            transfer.state = TransferState::Waiting;
        });
        let offer = self.publish(source).map_err(TransferState::Failed)?;

        let mut retries = Retries::default();
        loop {
            let start = Instant::now();
            let connection = shared.network.connect_to_peer(self.addr.clone()).await;
            let connecting = start.elapsed();
            let error = match connection {
                Err(e) => e.to_string(),
                Ok(_) => {
                    shared.update_entry(id, Entry::start_offer);
                    match shared.network.offer(self.peer, offer.clone()).await {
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
            shared.update_entry(id, |entry| {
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
    fn publish(&self, source: (SourceFile, ChunkHashes)) -> Result<Offer, String> {
        let file = source.1.id();
        let mut entries = self.shared.entries();
        if entries.sending(self.peer, file).next().is_some() {
            return Err("this file is already being sent to that peer".into());
        }
        let entry = entries.get(self.id).map_err(|e| e.to_string())?;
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
}
