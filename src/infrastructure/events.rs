use crate::core::{
    domain::DomainEvent,
    traits::{DomainResult, EventHandler, EventPublisher},
};
use async_trait::async_trait;
use futures::future::join_all;
use std::collections::VecDeque;
use std::sync::{Arc, PoisonError, RwLock};
use tracing::{error, info};

/// How many events [`InMemoryEventPublisher`] remembers.
const EVENT_LOG_CAPACITY: usize = 1024;

/// In-memory event publisher that keeps a log of the most recent events
#[derive(Default)]
pub struct InMemoryEventPublisher {
    handlers: RwLock<Vec<Arc<dyn EventHandler>>>,
    event_log: RwLock<VecDeque<DomainEvent>>,
}

impl InMemoryEventPublisher {
    pub fn new() -> Self {
        Self::default()
    }

    /// Get the most recently published events, oldest first
    pub async fn get_events(&self) -> Vec<DomainEvent> {
        let log = self.event_log.read();
        let log = log.unwrap_or_else(PoisonError::into_inner);
        log.iter().cloned().collect()
    }

    /// Clear the event log
    pub async fn clear_events(&self) {
        let log = self.event_log.write();
        log.unwrap_or_else(PoisonError::into_inner).clear();
    }

    fn record(&self, event: DomainEvent) {
        let log = self.event_log.write();
        let mut log = log.unwrap_or_else(PoisonError::into_inner);
        if log.len() == EVENT_LOG_CAPACITY {
            log.pop_front();
        }
        log.push_back(event);
    }
}

#[async_trait]
impl EventPublisher for InMemoryEventPublisher {
    async fn publish(&self, event: DomainEvent) -> DomainResult<()> {
        self.record(event.clone());

        // Copy the list so that the lock is not held while handlers run
        let handlers = self
            .handlers
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let results = join_all(handlers.iter().map(|h| h.handle_event(event.clone()))).await;
        for e in results.into_iter().filter_map(Result::err) {
            error!("Error in event handler: {}", e);
        }
        Ok(())
    }

    fn subscribe(&self, handler: Box<dyn EventHandler>) -> DomainResult<()> {
        self.handlers
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(handler.into());
        Ok(())
    }
}

/// Event handler for logging domain events
pub struct LoggingEventHandler;

#[async_trait]
impl EventHandler for LoggingEventHandler {
    async fn handle_event(&self, event: DomainEvent) -> DomainResult<()> {
        match &event {
            DomainEvent::PeerDiscovered { peer } => {
                info!(
                    "Peer discovered: {} with {} addresses",
                    peer.id.as_str(),
                    peer.addresses.len()
                );
            }
            DomainEvent::PeerConnected { peer_id } => {
                info!("Peer connected: {}", peer_id.as_str());
            }
            DomainEvent::PeerDisconnected { peer_id } => {
                info!("Peer disconnected: {}", peer_id.as_str());
            }
            DomainEvent::TransferStarted { transfer } => {
                info!(
                    "Transfer started: {} -> {}",
                    transfer.sender.as_str(),
                    transfer.receiver.as_str()
                );
            }
            DomainEvent::TransferProgress {
                transfer_id,
                progress,
            } => {
                info!(
                    "Transfer progress {}: {:.2}%",
                    transfer_id.as_str(),
                    progress.percentage
                );
            }
            DomainEvent::TransferCompleted { transfer_id } => {
                info!("Transfer completed: {}", transfer_id.as_str());
            }
            DomainEvent::TransferFailed {
                transfer_id,
                reason,
            } => {
                error!("Transfer failed {}: {}", transfer_id.as_str(), reason);
            }
            DomainEvent::ChunkReceived { transfer_id, chunk } => {
                info!(
                    "Chunk {} received for transfer {}",
                    chunk.index,
                    transfer_id.as_str()
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::domain::PeerId;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn test_in_memory_event_publisher() {
        let publisher = InMemoryEventPublisher::new();

        let peer_id = PeerId::new("test-peer-id".to_string());
        let event = DomainEvent::PeerConnected { peer_id };

        publisher.publish(event.clone()).await.unwrap();

        let events = publisher.get_events().await;
        assert_eq!(events.len(), 1);

        match &events[0] {
            DomainEvent::PeerConnected { peer_id } => {
                assert_eq!(peer_id.as_str(), "test-peer-id");
            }
            _ => panic!("Unexpected event type"),
        }
    }

    /// Forwards every event it sees to a channel
    struct Forward(mpsc::UnboundedSender<DomainEvent>);

    #[async_trait]
    impl EventHandler for Forward {
        async fn handle_event(&self, event: DomainEvent) -> DomainResult<()> {
            Ok(self.0.send(event)?)
        }
    }

    fn connected(id: usize) -> DomainEvent {
        DomainEvent::PeerConnected {
            peer_id: PeerId::new(id.to_string()),
        }
    }

    #[tokio::test]
    async fn event_log_keeps_only_the_latest_events() {
        let publisher = InMemoryEventPublisher::new();
        for id in 0..EVENT_LOG_CAPACITY + 1 {
            publisher.publish(connected(id)).await.unwrap();
        }
        let events = publisher.get_events().await;
        assert_eq!(events.len(), EVENT_LOG_CAPACITY);
        assert!(matches!(&events[0], DomainEvent::PeerConnected { peer_id } if peer_id.id == "1"));
    }

    // Subscribing used to panic on the current-thread runtime this test runs on
    #[tokio::test]
    async fn subscribers_receive_events() {
        let publisher = InMemoryEventPublisher::new();
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        publisher.subscribe(Box::new(Forward(seen_tx))).unwrap();

        publisher.publish(connected(7)).await.unwrap();
        assert!(seen.try_recv().is_ok());
    }
}
