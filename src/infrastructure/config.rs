use super::network::{is_relay_address, peer_id_of};
use crate::core::DomainResult;
use libp2p::Multiaddr;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

/// Public IPFS bootstrap nodes, used to join the global Kademlia DHT.
const DEFAULT_BOOTSTRAP_PEERS: [&str; 4] = [
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmNnooDu7bfjPFoTZYxMNLWUQJyrVwtbZg5gBMjTezGAJN",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmQCU2EcMqAqQPR2i9bChDtGNJchTbq5TbXJJ16u19uLTa",
    "/dnsaddr/bootstrap.libp2p.io/p2p/QmbLHAnMoJPWSCR5Zp7y9BDkkFBhYZyEjhY5bGHxpmmk9N",
    "/ip4/104.131.131.82/tcp/4001/p2p/QmaCpDMGvV2BGHeYERUEnRQAwe3N8SzbUtfsmvsqQLuvuJ",
];

/// Application configuration structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    pub data_directory: PathBuf,
    pub download_directory: PathBuf,
    /// 0 picks a free one
    pub default_port: u16,
    pub network: NetworkConfig,
}

/// Network-specific configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    /// Kademlia entry points. Leaving this empty turns the DHT off, so that peers are
    /// only found on the local network and through our relays.
    pub bootstrap_peers: Vec<String>,
    /// Find peers on the local network, and let them find us
    pub local_discovery: bool,
    /// Ask the router to pass on connections from the internet (UPnP)
    pub port_mapping: bool,
    /// Relays that peers can reach us through, and we them, with one address each. It
    /// ends in the peer ID of the relay.
    pub relays: Vec<Multiaddr>,
    /// Peers found on the local network count towards this limit, but are never
    /// refused because of it.
    pub max_connections: usize,
}

impl NetworkConfig {
    /// Turn off the DHT and UPnP, which would let the internet know about this node. It
    /// still uses the relays, and connects to the addresses that it is given.
    pub fn stay_local(&mut self) {
        self.bootstrap_peers.clear();
        self.port_mapping = false;
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        let home = std::env::home_dir().unwrap_or_else(|| ".".into());
        let data_dir = home.join(".cipherstream");

        Self {
            download_directory: data_dir.join("downloads"),
            data_directory: data_dir,
            default_port: 8000,
            network: NetworkConfig {
                bootstrap_peers: DEFAULT_BOOTSTRAP_PEERS.map(String::from).to_vec(),
                local_discovery: true,
                port_mapping: true,
                relays: Vec::new(),
                max_connections: 100,
            },
        }
    }
}

impl AppConfig {
    /// Load configuration from file, falling back to the default (with a
    /// warning) when the file cannot be read or parsed.
    pub fn load_or_default(config_path: Option<&str>) -> Self {
        let Some(path) = config_path else {
            return Self::default();
        };
        let loaded = std::fs::read_to_string(path)
            .map_err(|e| e.to_string())
            .and_then(|content| serde_json::from_str(&content).map_err(|e| e.to_string()));
        loaded.unwrap_or_else(|e| {
            tracing::warn!("Using default configuration, could not load {path}: {e}");
            Self::default()
        })
    }

    /// Save configuration to file
    pub fn save_to_file(&self, config_path: &str) -> Result<(), Box<dyn std::error::Error>> {
        let content = serde_json::to_string_pretty(self)?;
        std::fs::write(config_path, content)?;
        Ok(())
    }

    /// Ensure all directories exist
    pub fn ensure_directories(&self) -> Result<(), std::io::Error> {
        std::fs::create_dir_all(&self.data_directory)?;
        std::fs::create_dir_all(&self.download_directory)?;
        Ok(())
    }

    /// Validate configuration
    pub fn validate(&self) -> DomainResult<()> {
        if self.network.max_connections == 0 {
            return Err("Max connections must be greater than 0".into());
        }
        let mut ids = HashSet::new();
        for relay in &self.network.relays {
            if !ids.insert(peer_id_of(relay)) {
                let error = format!("There is another address of the same relay as {relay}");
                return Err(error.into());
            }
            if !is_relay_address(relay) {
                return Err(format!(
                    "Not the address of a relay: {relay}. It has to end in /p2p/ and a peer ID"
                )
                .into());
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = AppConfig::default();
        config.validate().expect("Default config should be valid");
        assert!(config.default_port > 0);
    }

    #[test]
    fn relays_need_an_address_and_a_peer_id() {
        let check = |relays: &[&str]| {
            let mut config = AppConfig::default();
            config.network.relays = relays.iter().map(|r| r.parse().unwrap()).collect();
            config.validate()
        };
        let id = libp2p::PeerId::random();
        let tcp = format!("/ip4/192.0.2.1/tcp/1/p2p/{id}");
        let quic = format!("/dns4/example.com/udp/1/quic-v1/p2p/{id}");
        check(&[&tcp]).unwrap();
        check(&[&quic]).unwrap();
        // The same relay
        assert!(check(&[&tcp, &quic]).is_err());
        assert!(check(&["/ip4/192.0.2.1/tcp/1"]).is_err());
        assert!(check(&[&format!("/p2p/{id}")]).is_err());
        assert!(check(&[&format!("{tcp}/p2p/{id}")]).is_err());
        assert!(check(&[&format!("{tcp}/p2p-circuit/p2p/{id}")]).is_err());
    }

    #[test]
    fn test_config_serialization() {
        let config = AppConfig::default();
        let json = serde_json::to_string(&config).expect("Should serialize");
        let _deserialized: AppConfig = serde_json::from_str(&json).expect("Should deserialize");
    }
}
