//! What a node has to know about earlier transfers, even after a restart.

use crate::infrastructure::data_dir::DataDir;
use crate::protocol::{ContentId, Offer, OfferId, OfferReply};
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::SystemTime;
use tracing::warn;

const FILE_NAME: &str = "transfers";

/// How many answers to remember. A sender that missed one asks again for a few
/// minutes, about a few files at a time.
const MAX_ANSWERS: usize = 512;

/// Kept in a file in the data directory
pub struct History {
    dir: Arc<DataDir>,
    contents: Contents,
    is_saved: bool,
}

#[derive(Default, Serialize, Deserialize)]
struct Contents {
    /// IDs are not used again. Otherwise a user who answers a question from
    /// before a restart could accept another file. The only exception is when the
    /// power fails, or somebody deletes this, right after an ID was shown.
    last_id: u64,
    /// The oldest one first
    answers: VecDeque<Answer>,
}

/// What we have told a peer about a file that it has offered
#[derive(Serialize, Deserialize)]
struct Answer {
    peer: Vec<u8>,
    offer: OfferId,
    file: ContentId,
    size: u64,
    reply: OfferReply,
}

impl History {
    pub fn open(dir: Arc<DataDir>) -> io::Result<Self> {
        let path = dir.path().join(FILE_NAME);
        let contents = match std::fs::read(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Contents::default(),
            contents => postcard::from_bytes(&contents?).unwrap_or_else(|e| {
                warn!("Starting over, as {} is damaged: {e}", path.display());
                // There never were as many transfers as seconds
                let now = SystemTime::UNIX_EPOCH.elapsed().unwrap_or_default();
                Contents {
                    last_id: now.as_secs(),
                    ..Contents::default()
                }
            }),
        };
        Ok(Self {
            dir,
            contents,
            is_saved: true,
        })
    }

    fn save(&mut self) -> io::Result<()> {
        self.is_saved = false;
        let contents = postcard::to_allocvec(&self.contents).map_err(io::Error::other)?;
        self.dir.write_private(FILE_NAME, &contents)?;
        self.is_saved = true;
        Ok(())
    }

    /// An ID that no transfer has had
    pub fn next_id(&mut self) -> io::Result<u64> {
        self.contents.last_id += 1;
        self.save()?;
        Ok(self.contents.last_id)
    }

    /// What we have answered to an offer, if anything
    pub fn answer(&self, peer: PeerId, offer: &Offer) -> Option<OfferReply> {
        let peer = peer.to_bytes();
        let mut answers = self.contents.answers.iter();
        let answer = answers.find(|answer| answer.offer == offer.id && answer.peer == peer)?;
        Some(if (answer.file, answer.size) == (offer.file, offer.size) {
            answer.reply.clone()
        } else {
            OfferReply::Refused("this was offered as another file before".into())
        })
    }

    /// Remember what we answer to an offer. The first answer stays, but doing this
    /// again saves it if that has failed before.
    pub fn record(&mut self, peer: PeerId, offer: &Offer, reply: OfferReply) {
        if self.answer(peer, offer).is_none() {
            if self.contents.answers.len() >= MAX_ANSWERS {
                self.contents.answers.pop_front();
            }
            self.contents.answers.push_back(Answer {
                peer: peer.to_bytes(),
                offer: offer.id,
                file: offer.file,
                size: offer.size,
                reply,
            });
            self.is_saved = false;
        }
        if !self.is_saved
            && let Err(e) = self.save()
        {
            // We still know it until we are restarted
            warn!("Failed to save the answer to an offer: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transfer::files::ChunkHashes;
    use std::path::Path;

    fn open(dir: &Path) -> History {
        History::open(DataDir::open(dir).unwrap().into()).unwrap()
    }

    fn offer(id: OfferId) -> Offer {
        Offer {
            id,
            file: ChunkHashes::from_pages(0, &[]).unwrap().id(),
            name: "a.txt".into(),
            size: 0,
        }
    }

    #[test]
    fn a_restart_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let (peer, other) = (PeerId::random(), PeerId::random());
        let mut history = open(dir.path());
        assert_eq!(history.next_id().unwrap(), 1);
        assert_eq!(history.next_id().unwrap(), 2);
        history.record(peer, &offer(7), OfferReply::Received);
        drop(history);

        let mut history = open(dir.path());
        assert_eq!(history.next_id().unwrap(), 3);
        assert_eq!(history.answer(peer, &offer(7)), Some(OfferReply::Received));
        assert_eq!(history.answer(peer, &offer(8)), None);
        assert_eq!(history.answer(other, &offer(7)), None);
        let bigger = Offer {
            size: 1,
            ..offer(7)
        };
        let reply = history.answer(peer, &bigger);
        assert!(matches!(reply, Some(OfferReply::Refused(_))));
    }

    #[test]
    fn an_answer_is_saved_once_that_is_possible() {
        let dir = tempfile::tempdir().unwrap();
        let peer = PeerId::random();
        let refused = OfferReply::Refused("declined".into());
        let mut history = open(dir.path());
        // The file cannot be written while this is in its place
        let obstacle = dir.path().join(FILE_NAME);
        std::fs::create_dir(&obstacle).unwrap();
        history.record(peer, &offer(7), refused.clone());
        std::fs::remove_dir(&obstacle).unwrap();
        // This is the answer that the peer may have got already
        history.record(peer, &offer(7), OfferReply::Received);
        drop(history);

        let history = open(dir.path());
        assert_eq!(history.answer(peer, &offer(7)), Some(refused));
    }

    #[test]
    fn it_does_not_grow_forever() {
        let dir = tempfile::tempdir().unwrap();
        let peer = PeerId::random();
        let mut history = open(dir.path());
        for id in 0..=MAX_ANSWERS as u128 {
            history.record(peer, &offer(id), OfferReply::Received);
        }
        assert_eq!(history.answer(peer, &offer(0)), None);
        assert!(history.answer(peer, &offer(1)).is_some());
        assert_eq!(history.contents.answers.len(), MAX_ANSWERS);
    }

    #[test]
    fn ids_are_not_used_again_if_it_is_damaged() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), b"\xff").unwrap();
        assert!(open(dir.path()).next_id().unwrap() > 1_000_000);
    }
}
