pub mod codec;
pub(crate) mod fetch;
pub mod files;
mod folders;
mod history;
mod index;
pub mod service;
pub mod types;

pub use codec::MessageCodec;
pub use index::SharedFile;
pub use service::{
    AcceptPolicy, Direction, Transfer, TransferState, Transfers,
    sharing::{FoundFile, MAX_FOUND, OwnFile},
    syncing::{Folder, FolderState},
};
pub use types::{ContentId, DataReply, DataRequest, Offer, OfferId, OfferReply, Query};
