use serde::{Deserialize, Serialize};
use std::time::SystemTime;

/// Core domain entity representing a peer in the network
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PeerId {
    pub id: String,
}

impl PeerId {
    pub fn new(id: String) -> Self {
        Self { id }
    }

    pub fn from_string(id: String) -> Self {
        Self { id }
    }

    pub fn as_str(&self) -> &str {
        &self.id
    }
}

impl From<libp2p::PeerId> for PeerId {
    fn from(peer_id: libp2p::PeerId) -> Self {
        Self {
            id: peer_id.to_string(),
        }
    }
}

impl From<PeerId> for String {
    fn from(peer_id: PeerId) -> String {
        peer_id.id
    }
}

impl Serialize for PeerId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.id.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for PeerId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let id = String::deserialize(deserializer)?;
        Ok(PeerId::new(id))
    }
}

/// Network peer information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Peer {
    pub id: PeerId,
    pub addresses: Vec<String>, // Multiaddr as strings for serialization
    pub last_seen: SystemTime,
    pub is_connected: bool,
}

/// Domain events that can occur in the system
#[derive(Debug, Clone)]
pub enum DomainEvent {
    PeerDiscovered { peer: Peer },
    PeerConnected { peer_id: PeerId },
    PeerDisconnected { peer_id: PeerId },
}
