//! Decides about files that peers offer, and receives them.
//!
//! Each file that is being received has one task, from the first offer until the
//! transfer has ended. Everything that happens to it is an [`Event`] for that
//! task, so nothing else touches the file.

use super::super::files::{ChunkHashes, PartialFile, check_name, printable};
use super::super::transfer::{Direction, Transfer, TransferState};
use super::entries::{Entry, Event, Stop};
use super::{Shared, blocking};
use crate::infrastructure::network::RequestError;
use crate::protocol::{
    CHUNKS_AT_ONCE, DataReply, DataRequest, MAX_FILE_SIZE, MAX_OFFERS, Offer, OfferId, OfferReply,
};
use futures::stream::{FuturesUnordered, StreamExt};
use libp2p::{PeerId, request_response::ResponseChannel};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tracing::info;

/// How many files may be on their way to us, including those that wait for the
/// user. A peer that is restarted can offer new ones while we still expect it to
/// continue the old ones.
const MAX_INCOMING: usize = 128;
const MAX_INCOMING_PER_PEER: usize = 2 * MAX_OFFERS;

/// How many cancelled offers to remember
const MAX_WITHDRAWN: usize = 128;

/// What a sender gets to know about problems on our side
const STORAGE_FAILED: &str = "the receiver could not store the file";

/// How long a sender has to come back after an interruption. This is longer than
/// it tries to.
const WAIT_FOR_SENDER: Duration = Duration::from_secs(15 * 60);

/// Why a file was not received
enum Failure {
    /// See [`Event::Stopped`]
    Stopped(Stop),
    /// See [`Event::Offered`]
    Offered(ResponseChannel<OfferReply>),
    /// The sender went away. It can be continued later.
    Interrupted(String),
    /// The data is not usable
    Failed(String),
    /// A problem on our side, which is none of the sender's business
    Storage(io::Error),
}

impl From<RequestError> for Failure {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Lost(_) => Self::Interrupted(error.to_string()),
            RequestError::Unsupported => Self::Failed(error.to_string()),
        }
    }
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Storage(error)
    }
}

struct Events(mpsc::UnboundedReceiver<Event>);

impl Events {
    /// Wait for something, unless an event ends this. Never use this for work
    /// that changes files, as it could not be waited for any more.
    async fn or<T>(&mut self, work: impl Future<Output = T>) -> Result<T, Failure> {
        let mut work = std::pin::pin!(work);
        loop {
            tokio::select! {
                biased;
                Some(event) = self.0.recv() => Self::check(event)?,
                result = &mut work => return Ok(result),
            }
        }
    }

    /// Fail if there was an event that ends the work
    fn check_all(&mut self) -> Result<(), Failure> {
        while let Ok(event) = self.0.try_recv() {
            Self::check(event)?;
        }
        Ok(())
    }

    fn check(event: Event) -> Result<(), Failure> {
        match event {
            Event::Accepted => Ok(()),
            Event::Stopped(stop) => Err(Failure::Stopped(stop)),
            Event::Offered(channel) => Err(Failure::Offered(channel)),
        }
    }
}

impl Shared {
    /// Start or continue to receive a file, unless there is an answer right away
    pub(super) fn receive_offer(
        self: &Arc<Self>,
        peer: PeerId,
        offer: Offer,
        channel: ResponseChannel<OfferReply>,
    ) -> Result<(), (ResponseChannel<OfferReply>, OfferReply)> {
        let refuse = |channel, reason: &str| Err((channel, OfferReply::Refused(reason.into())));
        if let Err(reason) = check_name(&offer.name) {
            return refuse(channel, reason);
        }
        if offer.size > MAX_FILE_SIZE {
            return refuse(channel, "the file is too large");
        }

        let mut entries = self.entries();
        // The sender may have missed how this has ended
        if let Some(reply) = entries.history.answer(peer, &offer) {
            return Err((channel, reply));
        }
        if entries.withdrawn.contains(&(peer, offer.id)) {
            return refuse(channel, Stop::Withdrawn.reason());
        }
        let is_other = |entry: &mut Entry| entry.is_receiving() && entry.file != Some(offer.file);
        if entries.offered(peer, offer.id).is_some_and(is_other) {
            return refuse(channel, "this is being offered as another file");
        }
        let same = |entry: &&mut Entry| entry.is_receiving() && entry.file == Some(offer.file);
        if let Some(entry) = entries.by_id.values_mut().find(same) {
            if entry.peer != peer {
                return refuse(channel, "another peer is sending this file already");
            }
            if entry.transfer.state.has_ended() {
                // It takes a moment to clean up after that
                return Err((channel, OfferReply::Interrupted));
            }
            // This is part of what our user has accepted. The name could have
            // been changed, but we use the one that we know.
            if entry.transfer.size != offer.size {
                return refuse(channel, "the size of the file is wrong");
            }
            // If the sender has started over, nobody waits for an answer to the
            // earlier offer. Withdrawing that one does not end this one.
            entry.offer_id = offer.id;
            entry.send(Event::Offered(channel));
            return Ok(());
        }

        let accepted = self.policy.everyone || self.policy.peers.contains(&peer);
        if !accepted && !self.policy.ask && entries.attendants == 0 {
            return refuse(channel, "the receiver does not accept files from you");
        }
        let incoming = entries.by_id.values().filter(|entry| entry.is_receiving());
        let (count, by_peer) = incoming.fold((0, 0), |(count, by_peer), entry| {
            (count + 1, by_peer + usize::from(entry.peer == peer))
        });
        if count >= MAX_INCOMING || by_peer >= MAX_INCOMING_PER_PEER {
            return refuse(channel, "the receiver is waiting for too many files");
        }

        let transfer = Transfer {
            id: 0,
            direction: Direction::Receiving,
            peer: peer.to_string(),
            name: offer.name.clone(),
            size: offer.size,
            done: 0,
            state: if accepted {
                TransferState::Waiting
            } else {
                TransferState::Asking
            },
            path: None,
        };
        let Ok(id) = entries.add(transfer, peer, offer.id) else {
            return refuse(channel, STORAGE_FAILED);
        };
        let (events_tx, events) = mpsc::unbounded_channel();
        if let Ok(entry) = entries.get(id) {
            entry.file = Some(offer.file);
            entry.events = Some(events_tx);
        }
        let incoming = Incoming {
            shared: self.clone(),
            id,
            peer,
            offer,
            channel: Some(channel),
            events: Events(events),
        };
        entries.spawn(id, incoming.receive(accepted));
        drop(entries);
        self.notify();
        Ok(())
    }

    /// The sender has cancelled an offer
    pub(super) fn withdraw(&self, peer: PeerId, offer_id: OfferId) {
        let mut entries = self.entries();
        if entries.withdrawn.len() >= MAX_WITHDRAWN {
            entries.withdrawn.pop_front();
        }
        entries.withdrawn.push_back((peer, offer_id));
        if let Some(entry) = entries.offered(peer, offer_id)
            && !entry.finishing
            && !entry.transfer.state.has_ended()
        {
            // What we have so far is kept, in case the file is sent again
            let id = entry.transfer.id;
            let state = TransferState::Failed(Stop::Withdrawn.reason().into());
            entries.stop(id, state, Stop::Withdrawn);
        }
        drop(entries);
        self.notify();
    }
}

/// What the task that receives a file works with
struct Incoming {
    id: u64,
    peer: PeerId,
    offer: Offer,
    /// Where the sender waits for the outcome, unless it has got one
    channel: Option<ResponseChannel<OfferReply>>,
    events: Events,
    /// Last, because it can be what keeps the network running
    shared: Arc<Shared>,
}

impl Incoming {
    async fn receive(mut self, accepted: bool) {
        let result = self.try_receive(accepted).await;
        let failed = |error: &str| TransferState::Failed(error.into());
        let (reply, state) = match result {
            Ok(path) => {
                info!("Received {}", path.display());
                self.shared.update(self.id, |transfer| {
                    transfer.done = transfer.size;
                    transfer.path = Some(path);
                });
                (OfferReply::Received, TransferState::Done)
            }
            // The state is set already, so this one is not used
            Err(Failure::Stopped(stop)) => (stop.reply(), TransferState::Cancelled),
            Err(Failure::Offered(_) | Failure::Interrupted(_)) => (
                OfferReply::Interrupted,
                failed("the sender did not come back"),
            ),
            Err(Failure::Failed(error)) => (OfferReply::Refused(error.clone()), failed(&error)),
            Err(Failure::Storage(error)) => (
                OfferReply::Refused(STORAGE_FAILED.into()),
                failed(&format!("failed to store the file: {error}")),
            ),
        };
        // Before anything that takes time, because the node can be stopped then
        let (reply, stopped) = self.shared.entries().end(self.id, state, reply);
        self.shared.notify();
        let (downloads, file) = (self.shared.downloads.clone(), self.offer.file);
        // There may be nothing to delete
        let _ = blocking(move || {
            if stopped == Some(Stop::Cancelled) {
                downloads.discard(file)
            } else {
                downloads.discard_empty(file)
            }
        })
        .await;
        // The sender may have just offered it again, and gets the same answer
        while let Ok(event) = self.events.0.try_recv() {
            if let Event::Offered(channel) = event {
                self.channel = Some(channel);
            }
        }
        // Again, as there may be space on the disk now that there was not before
        self.shared.entries().record(self.id, &reply);
        if let Some(channel) = self.channel {
            self.shared.network.reply_to_offer(channel, reply);
        }
    }

    async fn try_receive(&mut self, accepted: bool) -> Result<PathBuf, Failure> {
        if !accepted {
            self.wait_for_answer().await?;
        }
        loop {
            match self.download().await {
                Err(Failure::Offered(channel)) => self.channel = Some(channel),
                Err(Failure::Interrupted(error)) => {
                    let Offer { name, .. } = &self.offer;
                    info!("Receiving {name} was interrupted: {error}");
                    self.wait_for_sender().await?;
                }
                result => return result,
            }
            self.shared.set_state(self.id, TransferState::Waiting);
        }
    }

    async fn wait_for_answer(&mut self) -> Result<(), Failure> {
        // There is no event for the sender going away
        let mut check = tokio::time::interval(Duration::from_millis(500));
        loop {
            tokio::select! {
                biased;
                event = self.events.0.recv() => match event {
                    Some(Event::Accepted) => return Ok(()),
                    Some(Event::Offered(channel)) => self.channel = Some(channel),
                    Some(Event::Stopped(stop)) => return Err(Failure::Stopped(stop)),
                    // The entry is gone, which only happens after the end
                    None => return Err(Failure::Stopped(Stop::Declined)),
                },
                _ = check.tick() => {
                    let channel = self.channel.as_ref();
                    if !channel.is_some_and(ResponseChannel::is_open) {
                        // Unless the user has just answered
                        self.end_question();
                    }
                }
            }
        }
    }

    /// Stop asking about a file, because the sender went away
    fn end_question(&self) {
        let mut entries = self.shared.entries();
        if let Ok(entry) = entries.get(self.id)
            && entry.transfer.state == TransferState::Asking
        {
            let state = TransferState::Failed(Stop::Unanswered.reason().into());
            entries.stop(self.id, state, Stop::Unanswered);
        }
        drop(entries);
        self.shared.notify();
    }

    /// Wait until the sender offers the file again
    async fn wait_for_sender(&mut self) -> Result<(), Failure> {
        self.shared.set_state(self.id, TransferState::Interrupted);
        if let Some(channel) = self.channel.take() {
            self.shared
                .network
                .reply_to_offer(channel, OfferReply::Interrupted);
        }
        let wait = tokio::time::sleep(WAIT_FOR_SENDER);
        match self.events.or(wait).await {
            Err(Failure::Offered(channel)) => {
                self.channel = Some(channel);
                Ok(())
            }
            Err(e) => Err(e),
            Ok(()) => Err(Failure::Interrupted("the sender did not come back".into())),
        }
    }

    async fn download(&mut self) -> Result<PathBuf, Failure> {
        let _slot = self.events.or(self.shared.take_slot(self.id)).await?;
        let hashes = fetch_hashes(&self.shared, self.peer, &self.offer);
        let hashes = self.events.or(hashes).await??;
        let downloads = self.shared.downloads.clone();
        let progress = self.shared.progress(self.id);
        let open = blocking(move || PartialFile::open(downloads, hashes, progress)).await;
        // It also fails because of these
        self.events.check_all()?;
        let (partial, missing) = open?;
        let partial = self.fetch_chunks(partial, missing).await?;
        self.finish(partial).await
    }

    /// Get the chunks of a file that we do not have yet
    async fn fetch_chunks(
        &mut self,
        mut partial: PartialFile,
        missing: Vec<usize>,
    ) -> Result<PartialFile, Failure> {
        let mut done = self.offer.size;
        for index in &missing {
            done -= partial.hashes().chunk_size(*index).unwrap_or_default() as u64;
        }
        let mut missing = missing.into_iter();
        let mut chunks = FuturesUnordered::new();
        loop {
            self.shared.update(self.id, |transfer| {
                transfer.done = done;
                transfer.state = TransferState::Active;
            });
            while chunks.len() < CHUNKS_AT_ONCE
                && let Some(index) = missing.next()
            {
                let request = DataRequest::Chunk {
                    file: self.offer.file,
                    index: index as u32,
                    received: done,
                };
                let (shared, peer) = (&self.shared, self.peer);
                chunks.push(async move { (index, fetch(shared, peer, request).await) });
            }
            let Some((index, chunk)) = self.events.or(chunks.next()).await? else {
                return Ok(partial);
            };
            let chunk = chunk?;
            if !partial.hashes().matches(index, &chunk) {
                return Err(Failure::Failed("the sender sent wrong data".into()));
            }
            done += chunk.len() as u64;
            let write = blocking(move || partial.write(index, &chunk).map(|()| partial));
            partial = write.await?;
        }
    }

    /// Put a file that is complete where the user expects it. Returns where that is.
    async fn finish(&mut self, partial: PartialFile) -> Result<PathBuf, Failure> {
        // From here on it cannot be stopped any more. If it is offered again, the
        // sender gets its answer in a moment.
        if !self.start_finishing() {
            self.events.check_all()?;
            return Err(Failure::Stopped(Stop::Cancelled));
        }
        let (shared, id, name) = (self.shared.clone(), self.id, self.offer.name.clone());
        let finish = blocking(move || {
            let path = partial.finish(&name)?;
            // Also if the node is being stopped and nobody waits for this any more.
            // Otherwise the file would be received again.
            shared.entries().record(id, &OfferReply::Received);
            Ok(path)
        });
        Ok(finish.await?)
    }

    /// Returns false if the transfer was stopped before
    fn start_finishing(&self) -> bool {
        let mut entries = self.shared.entries();
        let Ok(entry) = entries.get(self.id) else {
            return false;
        };
        entry.finishing = !entry.transfer.state.has_ended();
        entry.finishing
    }
}

async fn fetch_hashes(
    shared: &Shared,
    peer: PeerId,
    offer: &Offer,
) -> Result<ChunkHashes, Failure> {
    let mut pages = Vec::new();
    for page in 0..ChunkHashes::page_count(offer.size) {
        let request = DataRequest::Hashes {
            file: offer.file,
            page: page as u32,
        };
        pages.push(fetch(shared, peer, request).await?);
    }
    ChunkHashes::from_pages(offer.size, &pages)
        .filter(|hashes| hashes.id() == offer.file)
        .ok_or_else(|| Failure::Failed("the sender sent wrong hashes".into()))
}

async fn fetch(shared: &Shared, peer: PeerId, request: DataRequest) -> Result<Vec<u8>, Failure> {
    match shared.network.request_data(peer, request).await? {
        DataReply::Data(data) => Ok(data),
        DataReply::NotOffered => {
            let error = "the sender does not offer the file any more";
            Err(Failure::Interrupted(error.into()))
        }
        DataReply::Refused(reason) => Err(Failure::Failed(printable(&reason))),
        DataReply::Withdrawn => Err(Failure::Failed("the sender sent a wrong reply".into())),
    }
}
