use crate::control::ControlServer;
use crate::core::traits::{DomainResult, EventPublisher};
use crate::infrastructure::{AppConfig, LibP2pNetworkService, data_dir::DataDir};
use std::sync::Arc;

/// A node with a permanent identity that can be controlled by other processes.
///
/// Dropping this stops it. Its data directory stays locked until it has stopped.
pub struct Node {
    // First, so that commands do not find a node without a network
    _control: ControlServer,
    network: Arc<LibP2pNetworkService>,
}

impl Node {
    /// Start a node that keeps its state in `dir`, and listens on
    /// `config.default_port`
    pub async fn start(
        config: Arc<AppConfig>,
        event_publisher: Arc<dyn EventPublisher>,
        dir: DataDir,
    ) -> DomainResult<Self> {
        let port = config.default_port;
        let dir = Arc::new(dir);
        let network =
            LibP2pNetworkService::with_data_dir(config, event_publisher, dir.clone()).await?;
        network.start(port).await?;

        let network = Arc::new(network);
        Ok(Self {
            _control: ControlServer::start(&dir, network.clone()).await?,
            network,
        })
    }

    pub fn network(&self) -> &LibP2pNetworkService {
        &self.network
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::InMemoryEventPublisher;
    use std::time::Duration;

    #[tokio::test]
    async fn the_data_directory_is_locked_until_the_network_has_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AppConfig {
            default_port: 0,
            ..AppConfig::default()
        };
        config.network.bootstrap_peers.clear();
        let publisher = Arc::new(InMemoryEventPublisher::new());
        let data_dir = DataDir::open(dir.path()).unwrap();
        let node = Node::start(Arc::new(config), publisher, data_dir)
            .await
            .unwrap();

        drop(node);
        // The tasks of the node have had no chance to run and notice this yet
        assert!(DataDir::open(dir.path()).is_err());
        let stopped = async {
            while DataDir::open(dir.path()).is_err() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let stopped = tokio::time::timeout(Duration::from_secs(20), stopped).await;
        stopped.expect("the node does not stop");
    }
}
