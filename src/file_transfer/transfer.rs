//! What users get to know, and decide, about transfers.

use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

/// Which files to receive
#[derive(Debug, Clone, Default)]
pub struct AcceptPolicy {
    /// Accept everything from anybody
    pub everyone: bool,
    /// Accept everything from these peers
    pub peers: HashSet<PeerId>,
    /// Let the user decide about the rest. Otherwise it is refused.
    pub ask: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Sending,
    Receiving,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferState {
    /// Hashing the file to send, once it is its turn
    Preparing,
    /// Our user has to accept or refuse the file
    Asking,
    /// For the receiver to accept the file, or for other transfers to end
    Waiting,
    Active,
    /// Continues once there is a connection again
    Interrupted,
    Done,
    /// The receiver did not want the file
    Refused(String),
    Failed(String),
    Cancelled,
}

impl TransferState {
    pub fn has_ended(&self) -> bool {
        matches!(
            self,
            Self::Done | Self::Refused(_) | Self::Failed(_) | Self::Cancelled
        )
    }
}

/// A file that is, or was, sent or received
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transfer {
    pub id: u64,
    pub direction: Direction,
    pub peer: String,
    pub name: String,
    pub size: u64,
    /// How many bytes have been transferred, or hashed while preparing
    pub done: u64,
    pub state: TransferState,
    /// Where the file is. If we receive it, only known at the end.
    pub path: Option<PathBuf>,
}
