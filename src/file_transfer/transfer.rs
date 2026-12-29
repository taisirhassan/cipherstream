//! What users get to know, and decide, about transfers.

use libp2p::PeerId;
use serde::{Deserialize, Serialize, Serializer};
use std::collections::HashSet;
use std::path::PathBuf;

/// Which files to receive
#[derive(Debug, Clone, Default)]
pub struct AcceptPolicy {
    /// Accept everything from anybody
    pub everyone: bool,
    /// Accept everything from these peers
    pub peers: HashSet<PeerId>,
    /// Let the user decide about the rest. Otherwise it is refused, unless there is
    /// an [`Attendant`](super::service::Attendant).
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
    /// Who sends or receives the file, or who has published it if our user has
    /// asked for it
    pub peer: String,
    /// How many peers we get the file from, if our user has asked for it
    pub sources: Option<usize>,
    pub name: String,
    pub size: u64,
    /// How many bytes have been transferred, or hashed while preparing
    pub done: u64,
    pub state: TransferState,
    /// Where the file is. If we receive it, only known at the end.
    #[serde(serialize_with = "serialize_lossy")]
    pub path: Option<PathBuf>,
}

/// Paths are only for users to read. One that is not valid Unicode must not be a
/// reason to show nothing at all, which is what serde does about it.
fn serialize_lossy<S: Serializer>(path: &Option<PathBuf>, to: S) -> Result<S::Ok, S::Error> {
    path.as_ref()
        .map(|path| path.to_string_lossy())
        .serialize(to)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_transfer_with_an_odd_path_can_be_shown() {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::OsStr::from_bytes(b"/x/\xff/a.txt");
        let transfer = Transfer {
            id: 1,
            direction: Direction::Receiving,
            peer: String::new(),
            sources: None,
            name: "a.txt".into(),
            size: 0,
            done: 0,
            state: TransferState::Done,
            path: Some(path.into()),
        };
        let json = serde_json::to_string(&transfer).unwrap();
        let shown: Transfer = serde_json::from_str(&json).unwrap();
        assert_eq!(shown.path, Some("/x/\u{fffd}/a.txt".into()));
    }
}
