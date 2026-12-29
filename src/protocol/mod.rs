//! The messages that nodes exchange to transfer a file.
//!
//! The sender offers a file. That request is answered only once the receiver has
//! the file or does not want it, so the connection stays open until then. In the
//! meantime the receiver requests the data, in chunks that it can verify.
//!
//! Both the network, which carries these messages, and the file transfers, which
//! give them a meaning, build on this. It knows about neither of them.

mod codec;

pub use codec::{Message, MessageCodec};
use serde::{Deserialize, Serialize};

pub const OFFER_PROTOCOL: &str = "/cipherstream/offer/1.0.0";
pub const DATA_PROTOCOL: &str = "/cipherstream/data/1.0.0";

/// Files are transferred and verified in pieces of this size
pub const CHUNK_SIZE: usize = 1024 * 1024;

/// Limits the memory taken up by the chunk hashes of a file, to 32 MiB
pub const MAX_FILE_SIZE: u64 = 1024 * 1024 * 1024 * 1024;

/// The most that a message without file data may take up
const MAX_CONTROL_SIZE: usize = 4 * 1024;

// How much the file transfers ask of a peer at a time. The network has to have
// room for that.

/// How many files are offered to a peer at a time. The others wait.
pub(crate) const MAX_OFFERS: usize = 8;

/// How many files are downloaded from a peer at a time. The others wait.
pub(crate) const MAX_DOWNLOADS_PER_PEER: usize = 4;

/// How many chunks of a file are requested at a time, so that the connection is
/// busy while we wait for the next one
pub(crate) const CHUNKS_AT_ONCE: usize = 4;

/// Identifies the contents of a file, whatever its name is
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ContentId(pub(crate) [u8; 32]);

impl ContentId {
    pub fn to_hex(&self) -> String {
        hex::encode(self.0)
    }

    /// Whether this is what [`Self::to_hex`] returns for some file
    pub(crate) fn is_hex(text: &str) -> bool {
        hex::decode_to_slice(text, &mut [0; 32]).is_ok() && !text.contains(char::is_uppercase)
    }
}

/// Chosen at random by the sender
pub type OfferId = u128;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Offer {
    /// Stays the same when the file is offered again because the connection was
    /// lost, so that the receiver knows what it has decided or done already
    pub id: OfferId,
    pub file: ContentId,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum OfferReply {
    /// The receiver has the whole file, and has verified it
    Received,
    /// The receiver does not want the file or cannot store it, for this reason
    Refused(String),
    /// The receiver could not get all of the data. It continues where it stopped
    /// when the file is offered again.
    Interrupted,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DataRequest {
    /// The hashes of the chunks of a file, of which each page holds as many as
    /// fit in a chunk
    Hashes { file: ContentId, page: u32 },
    Chunk {
        file: ContentId,
        index: u32,
        /// How many bytes the receiver has so far, to show to the sender
        received: u64,
    },
    /// The sender has cancelled an offer. That would not get through as part of
    /// the other protocol while there are as many offers as it allows.
    Withdraw(OfferId),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum DataReply {
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    /// The file is not offered to this peer, at least not now: the sender may
    /// have been restarted. If it was cancelled, the offer is withdrawn as well.
    NotOffered,
    /// There is no such data, or it cannot be read
    Refused(String),
    /// The offer is forgotten, if there was one
    Withdrawn,
}

impl Message for Offer {
    const MAX_SIZE: usize = MAX_CONTROL_SIZE;
}

impl Message for OfferReply {
    const MAX_SIZE: usize = MAX_CONTROL_SIZE;
}

impl Message for DataRequest {
    const MAX_SIZE: usize = MAX_CONTROL_SIZE;
}

impl Message for DataReply {
    const MAX_SIZE: usize = CHUNK_SIZE + MAX_CONTROL_SIZE;
}
