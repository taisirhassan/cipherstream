//! Who can get what a node shares, or use a relay.

use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Who can find and get a file or a folder that we share, or use our relay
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
