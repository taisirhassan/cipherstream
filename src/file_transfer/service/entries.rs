//! Tracks transfers and saves their history synchronously. No method awaits.

use super::super::files::{ChunkHashes, SourceFile};
use super::super::history::History;
use super::super::transfer::{Direction, Transfer, TransferState};
use crate::core::DomainResult;
use crate::protocol::{ContentId, Offer, OfferId, OfferReply};
use libp2p::{PeerId, request_response::ResponseChannel};
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// When a transfer starts, the oldest ones that have ended are forgotten, so that
/// there are no more than this together with the new one
const MAX_ENDED: usize = 100;

pub(super) struct Entries {
    pub(super) history: History,
    pub(super) by_id: BTreeMap<u64, Entry>,
    /// The most recent offers that their senders have cancelled. The offer can
    /// arrive after that.
    pub(super) withdrawn: VecDeque<(PeerId, OfferId)>,
    /// How many [`Attendant`](super::Attendant)s there are
    pub(super) attendants: usize,
    /// The service was dropped, so nothing may be started any more
    pub(super) closed: bool,
}

pub(super) struct Entry {
    pub(super) transfer: Transfer,
    /// Who sends or receives the file. This is us if our user has asked for it.
    pub(super) peer: PeerId,
    /// Chosen by the sender. If our user has asked for the file, there is no offer,
    /// and this means nothing.
    pub(super) offer_id: OfferId,
    /// Unknown until a file to send has been hashed
    pub(super) file: Option<ContentId>,
    /// Takes up one of the places that are limited, see
    /// [`Shared::take_slot`](super::Shared::take_slot)
    pub(super) has_slot: bool,
    /// A file that the peer may request from us
    pub(super) source: Option<Arc<(SourceFile, ChunkHashes)>>,
    /// When the peer began to request it, after we have offered it
    requested: Option<Instant>,
    /// Goes to the task that receives the file, for as long as there is one
    pub(super) events: Option<mpsc::UnboundedSender<Event>>,
    /// The file is complete, so it is too late to cancel
    pub(super) finishing: bool,
    /// Why we do not receive the file any more, unless that ended by itself
    stopped: Option<Stop>,
    pub(super) task: Option<AbortHandle>,
}

/// Something that happens to a file while it is being received
pub(super) enum Event {
    /// Our user wants the file
    Accepted,
    /// Whoever did this has set the state already
    Stopped(Stop),
    /// The sender has lost the connection, and offers the file again
    Offered(ResponseChannel<OfferReply>),
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum Stop {
    /// Our user does not want the file
    Declined,
    /// Our user has not answered, and nobody waits for that any more
    Unanswered,
    /// By our user, while receiving the file
    Cancelled,
    /// By the sender
    Withdrawn,
}

impl Stop {
    /// What to tell the sender
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::Declined => "declined",
            Self::Cancelled => "cancelled by the receiver",
            Self::Withdrawn => "cancelled by the sender",
            Self::Unanswered => "the sender went away",
        }
    }

    pub(super) fn reply(self) -> OfferReply {
        match self {
            // We can ask again if the sender comes back
            Self::Unanswered => OfferReply::Interrupted,
            _ => OfferReply::Refused(self.reason().into()),
        }
    }
}

impl Entries {
    pub(super) fn new(history: History) -> Self {
        Self {
            history,
            by_id: BTreeMap::new(),
            withdrawn: VecDeque::new(),
            attendants: 0,
            closed: false,
        }
    }

    pub(super) fn add(
        &mut self,
        mut transfer: Transfer,
        peer: PeerId,
        offer_id: OfferId,
    ) -> io::Result<u64> {
        let id = self.history.next_id()?;
        transfer.id = id;
        // Those with a task may still have to clean up
        let ended = |entry: &Entry| entry.transfer.state.has_ended() && !entry.is_receiving();
        let count = self.by_id.values().filter(|entry| ended(entry)).count();
        // The oldest ones, and room for this one
        let mut excess = (count + 1).saturating_sub(MAX_ENDED);
        self.by_id.retain(|_, entry| {
            let remove = excess > 0 && ended(entry);
            excess -= usize::from(remove);
            !remove
        });

        let entry = Entry {
            transfer,
            peer,
            offer_id,
            file: None,
            has_slot: false,
            source: None,
            requested: None,
            events: None,
            finishing: false,
            stopped: None,
            task: None,
        };
        self.by_id.insert(id, entry);
        Ok(id)
    }

    pub(super) fn get(&mut self, id: u64) -> DomainResult<&mut Entry> {
        let entry = self.by_id.get_mut(&id);
        Ok(entry.ok_or_else(|| format!("There is no transfer {id}"))?)
    }

    /// Files that we are sending to a peer
    pub(super) fn sending(
        &mut self,
        peer: PeerId,
        file: ContentId,
    ) -> impl Iterator<Item = &mut Entry> {
        self.by_id.values_mut().filter(move |entry| {
            entry.peer == peer
                && entry.file == Some(file)
                && entry.transfer.direction == Direction::Sending
                && !entry.transfer.state.has_ended()
        })
    }

    /// What a peer has offered to us with this ID
    pub(super) fn offered(&mut self, peer: PeerId, offer_id: OfferId) -> Option<&mut Entry> {
        // The most recent one, if this was given up and tried again
        self.by_id.values_mut().rev().find(|entry| {
            entry.peer == peer
                && entry.offer_id == offer_id
                && entry.transfer.direction == Direction::Receiving
        })
    }

    pub(super) fn spawn(&mut self, id: u64, task: impl Future<Output = ()> + Send + 'static) {
        if !self.closed
            && let Some(entry) = self.by_id.get_mut(&id)
        {
            entry.task = Some(tokio::spawn(task).abort_handle());
        }
    }

    /// Stop receiving a file. This is final, even if the node is stopped before the
    /// task that receives the file gets to know about it.
    pub(super) fn stop(&mut self, id: u64, state: TransferState, stop: Stop) {
        if let Some(entry) = self.by_id.get_mut(&id) {
            entry.transfer.state = state;
            entry.stopped = Some(stop);
            entry.send(Event::Stopped(stop));
        }
        self.record(id, &stop.reply());
    }

    /// The task that receives a file has ended. Returns what to tell the sender, and
    /// whether this was stopped. That counts even if something else went wrong
    /// before the task got to know about it.
    pub(super) fn end(
        &mut self,
        id: u64,
        state: TransferState,
        reply: OfferReply,
    ) -> (OfferReply, Option<Stop>) {
        let mut stopped = None;
        if let Some(entry) = self.by_id.get_mut(&id) {
            stopped = entry.stopped;
            if stopped.is_none() {
                entry.transfer.state = state;
            }
        }
        let reply = stopped.map_or(reply, Stop::reply);
        self.record(id, &reply);
        (reply, stopped)
    }

    /// Remember what we answer to the most recent offer of a file, unless there is
    /// an answer already
    pub(super) fn record(&mut self, id: u64, reply: &OfferReply) {
        if let Some(entry) = self.by_id.get(&id)
            && let Some(file) = entry.file
            // Otherwise nobody has offered it
            && entry.transfer.sources.is_none()
            // This is no answer, as the file can be offered again
            && *reply != OfferReply::Interrupted
        {
            let offer = Offer {
                id: entry.offer_id,
                file,
                name: entry.transfer.name.clone(),
                size: entry.transfer.size,
            };
            self.history.record(entry.peer, &offer, reply.clone());
        }
    }
}

impl Entry {
    /// Whether there is a task that receives this file
    pub(super) fn is_receiving(&self) -> bool {
        self.events
            .as_ref()
            .is_some_and(|events| !events.is_closed())
    }

    pub(super) fn send(&self, event: Event) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }

    /// We are about to offer the file
    pub(super) fn start_offer(&mut self) {
        self.transfer.state = TransferState::Waiting;
        self.requested = None;
    }

    /// The peer has requested some of the file
    pub(super) fn requested(&mut self) {
        self.requested.get_or_insert_with(Instant::now);
        self.transfer.state = TransferState::Active;
    }

    /// The offer has failed. Returns for how long the peer has tried to get the
    /// file, without the time that it took to decide.
    pub(super) fn interrupted(&mut self) -> Duration {
        self.transfer.state = TransferState::Interrupted;
        let requested = self.requested.take();
        requested.map_or(Duration::ZERO, |requested| requested.elapsed())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::data_dir::DataDir;

    fn open_entries(dir: &std::path::Path) -> Entries {
        let data_dir = DataDir::open(dir).unwrap();
        Entries::new(History::open(data_dir.into()).unwrap())
    }

    fn transfer(direction: Direction, state: TransferState) -> Transfer {
        Transfer {
            id: 0,
            direction,
            peer: String::new(),
            sources: None,
            name: "a.txt".into(),
            size: 0,
            done: 0,
            state,
            path: None,
        }
    }

    #[test]
    fn only_so_many_ended_transfers_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = open_entries(dir.path());
        let add = |entries: &mut Entries, state| {
            let transfer = transfer(Direction::Sending, state);
            entries.add(transfer, PeerId::random(), 0).unwrap()
        };
        let waiting = add(&mut entries, TransferState::Waiting);
        // Many can end at the same time
        for _ in 0..MAX_ENDED + 20 {
            add(&mut entries, TransferState::Active);
        }
        for entry in entries.by_id.values_mut().skip(1) {
            entry.transfer.state = TransferState::Done;
        }
        let last = add(&mut entries, TransferState::Done);
        assert_eq!(entries.by_id.len(), 1 + MAX_ENDED);
        for id in [waiting, last - 1, last] {
            assert!(entries.by_id.contains_key(&id), "{id}");
        }
    }

    #[test]
    fn stopping_is_final_at_once() {
        let offer = |id| Offer {
            id,
            file: ChunkHashes::from_pages(0, &[]).unwrap().id(),
            name: "a.txt".into(),
            size: 0,
        };
        let stops = [
            Stop::Declined,
            Stop::Cancelled,
            Stop::Withdrawn,
            Stop::Unanswered,
        ];
        let dir = tempfile::tempdir().unwrap();
        let peer = PeerId::random();
        for (offer_id, stop) in (0..).zip(stops) {
            let mut entries = open_entries(dir.path());
            let transfer = transfer(Direction::Receiving, TransferState::Asking);
            let id = entries.add(transfer, peer, offer_id).unwrap();
            entries.get(id).unwrap().file = Some(offer(offer_id).file);
            entries.stop(id, TransferState::Cancelled, stop);
            drop(entries);

            // There was no task that could have done anything about it. We can ask
            // again only if there was no answer.
            let expected = (stop != Stop::Unanswered).then(|| stop.reply());
            let history = open_entries(dir.path()).history;
            assert_eq!(history.answer(peer, &offer(offer_id)), expected);
        }
    }

    #[test]
    fn stopping_counts_more_than_a_later_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = open_entries(dir.path());
        let mut add = |offer_id| {
            let transfer = transfer(Direction::Receiving, TransferState::Active);
            entries.add(transfer, PeerId::random(), offer_id).unwrap()
        };
        let (cancelled, failed) = (add(1), add(2));
        let state = TransferState::Failed("the disk is full".into());
        let reply = OfferReply::Refused("the receiver could not store the file".into());

        entries.stop(cancelled, TransferState::Cancelled, Stop::Cancelled);
        let end = entries.end(cancelled, state.clone(), reply.clone());
        assert!(end == (Stop::Cancelled.reply(), Some(Stop::Cancelled)));
        let entry = entries.get(cancelled).unwrap();
        assert_eq!(entry.transfer.state, TransferState::Cancelled);

        assert!(entries.end(failed, state.clone(), reply.clone()) == (reply, None));
        assert_eq!(entries.get(failed).unwrap().transfer.state, state);
    }

    #[tokio::test(start_paused = true)]
    async fn time_to_decide_is_not_wasted() {
        let dir = tempfile::tempdir().unwrap();
        let mut entries = open_entries(dir.path());
        let transfer = transfer(Direction::Sending, TransferState::Preparing);
        let id = entries.add(transfer, PeerId::random(), 1).unwrap();
        let entry = entries.get(id).unwrap();
        let minute = Duration::from_secs(60);

        entry.start_offer();
        tokio::time::advance(6 * minute).await;
        entry.requested();
        tokio::time::advance(minute).await;
        entry.requested();
        tokio::time::advance(minute).await;
        assert_eq!(entry.interrupted(), 2 * minute);

        // A late request from before does not count for the next offer
        entry.requested();
        tokio::time::advance(minute).await;
        entry.start_offer();
        tokio::time::advance(minute).await;
        assert_eq!(entry.interrupted(), Duration::ZERO);
    }
}
