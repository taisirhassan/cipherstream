use super::domain::*;
use async_trait::async_trait;
use std::error::Error;
use std::path::Path;

/// Result type for domain operations
pub type DomainResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

/// Service trait for network operations
#[async_trait]
pub trait NetworkService: Send + Sync {
    async fn start_listening(&self, port: u16) -> DomainResult<()>;
    async fn send_message(&self, peer_id: &PeerId, message: Vec<u8>) -> DomainResult<()>;
    async fn broadcast_message(&self, message: Vec<u8>) -> DomainResult<()>;
}

/// Event handler trait for domain events
#[async_trait]
pub trait EventHandler: Send + Sync {
    async fn handle_event(&self, event: DomainEvent) -> DomainResult<()>;
}

/// Event publisher trait for publishing domain events
#[async_trait]
pub trait EventPublisher: Send + Sync {
    async fn publish(&self, event: DomainEvent) -> DomainResult<()>;
    fn subscribe(&self, handler: Box<dyn EventHandler>) -> DomainResult<()>;
}

/// Configuration trait for accessing application configuration
pub trait Configuration: Send + Sync {
    fn get_data_directory(&self) -> &Path;
    fn get_download_directory(&self) -> &Path;
    fn get_default_port(&self) -> u16;
}
