use crate::core::traits::{Configuration, DomainResult};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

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
    /// Kademlia entry points. Leaving this empty turns the DHT off, so that
    /// peers are only found on the local network.
    pub bootstrap_peers: Vec<String>,
    /// Find peers on the local network, and let them find us
    pub local_discovery: bool,
    /// Peers found on the local network count towards this limit, but are never
    /// refused because of it.
    pub max_connections: usize,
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

        Ok(())
    }
}

impl Configuration for AppConfig {
    fn get_data_directory(&self) -> &Path {
        &self.data_directory
    }

    fn get_download_directory(&self) -> &Path {
        &self.download_directory
    }

    fn get_default_port(&self) -> u16 {
        self.default_port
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
    fn test_config_serialization() {
        let config = AppConfig::default();
        let json = serde_json::to_string(&config).expect("Should serialize");
        let _deserialized: AppConfig = serde_json::from_str(&json).expect("Should deserialize");
    }
}
