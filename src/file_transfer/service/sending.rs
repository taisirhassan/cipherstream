//! Offers files to peers, and hands out what they request.

use super::super::files::{ChunkHashes, SourceFile, printable};
use super::super::transfer::TransferState;
use super::entries::Entry;
use super::{Shared, blocking};
use crate::infrastructure::network::RequestError;
use crate::protocol::{ContentId, DataReply, DataRequest, Offer, OfferReply};
use libp2p::{Multiaddr, PeerId};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::Instant;
use tracing::info;

/// How long to keep trying to reach a receiver without getting any further
const RETRY_FOR: Duration = Duration::from_secs(5 * 60);
const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30);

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

impl Shared {
    pub(super) async fn answer_request(&self, peer: PeerId, request: DataRequest) -> DataReply {
        let refuse = |reason: &str| DataReply::Refused(reason.into());
        match request {
            DataRequest::Withdraw(offer_id) => {
                self.withdraw(peer, offer_id);
                DataReply::Withdrawn
            }
            DataRequest::Hashes { file, page } => match self.source(peer, file, None) {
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
                let Some(source) = self.source(peer, file, Some(received)) else {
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

    /// Find a file that a peer requests from us, and note how much of it it has.
    /// Whether we have a file is nobody's business unless we have offered it.
    fn source(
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

/// Decides when to try again to send a file, and when to give up
#[derive(Default)]
struct Retries {
    /// How far the receiver has got
    done: u64,
    /// How often, and for how long, we have tried without getting any further
    failures: u32,
    wasted: Duration,
}

impl Retries {
    /// How long to wait after an attempt that took up some time without success
    fn next(&mut self, done: u64, wasted: Duration) -> Option<Duration> {
        if done > self.done {
            *self = Self {
                done,
                ..Self::default()
            };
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
        assert_eq!(Retries::default().next(0, 2 * RETRY_FOR), None);
        assert!(Retries::default().next(1, 2 * RETRY_FOR).is_some());
    }
}
