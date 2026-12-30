//! Who can get what this node shares.

use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Who can find and get a file or a folder that we share
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Access {
    /// Any peer that connects to us
    Everyone,
    /// These peers, who have proven who they are when they connected
    Only(BTreeSet<PeerId>),
}

impl Access {
    pub fn allows(&self, peer: &PeerId) -> bool {
        match self {
            Self::Everyone => true,
            Self::Only(peers) => peers.contains(peer),
        }
    }
}
