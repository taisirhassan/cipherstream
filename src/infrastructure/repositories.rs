use crate::core::{domain::*, traits::*};
use async_trait::async_trait;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::HashMap;
use std::marker::PhantomData;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio::task::spawn_blocking;
use tracing::warn;

/// In-memory repository for files (could be replaced with database implementation)
pub struct InMemoryFileRepository {
    files: Arc<RwLock<HashMap<FileId, File>>>,
}

impl InMemoryFileRepository {
    pub fn new() -> Self {
        Self {
            files: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryFileRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl FileRepository for InMemoryFileRepository {
    async fn save_file(&self, file: &File) -> DomainResult<()> {
        let mut files = self.files.write().await;
        files.insert(file.id.clone(), file.clone());
        Ok(())
    }

    async fn find_file_by_id(&self, id: &FileId) -> DomainResult<Option<File>> {
        let files = self.files.read().await;
        Ok(files.get(id).cloned())
    }

    async fn find_files_by_name(&self, name: &str) -> DomainResult<Vec<File>> {
        let files = self.files.read().await;
        let matching_files: Vec<File> = files
            .values()
            .filter(|file| file.name.contains(name))
            .cloned()
            .collect();
        Ok(matching_files)
    }

    async fn list_all_files(&self) -> DomainResult<Vec<File>> {
        let files = self.files.read().await;
        Ok(files.values().cloned().collect())
    }

    async fn delete_file(&self, id: &FileId) -> DomainResult<()> {
        let mut files = self.files.write().await;
        files.remove(id);
        Ok(())
    }
}

/// In-memory repository for transfers
pub struct InMemoryTransferRepository {
    transfers: Arc<RwLock<HashMap<TransferId, Transfer>>>,
}

impl InMemoryTransferRepository {
    pub fn new() -> Self {
        Self {
            transfers: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryTransferRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl TransferRepository for InMemoryTransferRepository {
    async fn save_transfer(&self, transfer: &Transfer) -> DomainResult<()> {
        let mut transfers = self.transfers.write().await;
        transfers.insert(transfer.id.clone(), transfer.clone());
        Ok(())
    }

    async fn find_transfer_by_id(&self, id: &TransferId) -> DomainResult<Option<Transfer>> {
        let transfers = self.transfers.read().await;
        Ok(transfers.get(id).cloned())
    }

    async fn find_transfers_by_sender(&self, sender: &PeerId) -> DomainResult<Vec<Transfer>> {
        let transfers = self.transfers.read().await;
        let matching_transfers: Vec<Transfer> = transfers
            .values()
            .filter(|transfer| transfer.sender == *sender)
            .cloned()
            .collect();
        Ok(matching_transfers)
    }

    async fn find_transfers_by_receiver(&self, receiver: &PeerId) -> DomainResult<Vec<Transfer>> {
        let transfers = self.transfers.read().await;
        let matching_transfers: Vec<Transfer> = transfers
            .values()
            .filter(|transfer| transfer.receiver == *receiver)
            .cloned()
            .collect();
        Ok(matching_transfers)
    }

    async fn list_active_transfers(&self) -> DomainResult<Vec<Transfer>> {
        let transfers = self.transfers.read().await;
        let active_transfers: Vec<Transfer> = transfers
            .values()
            .filter(|transfer| {
                matches!(
                    transfer.status,
                    TransferStatus::InProgress | TransferStatus::Pending
                )
            })
            .cloned()
            .collect();
        Ok(active_transfers)
    }

    async fn update_transfer_status(
        &self,
        id: &TransferId,
        status: TransferStatus,
    ) -> DomainResult<()> {
        let mut transfers = self.transfers.write().await;
        if let Some(transfer) = transfers.get_mut(id) {
            transfer.status = status;
        }
        Ok(())
    }

    async fn update_transfer_progress(
        &self,
        id: &TransferId,
        progress: TransferProgress,
    ) -> DomainResult<()> {
        let mut transfers = self.transfers.write().await;
        if let Some(transfer) = transfers.get_mut(id) {
            transfer.progress = progress;
        }
        Ok(())
    }
}

/// In-memory repository for peers
pub struct InMemoryPeerRepository {
    peers: Arc<RwLock<HashMap<PeerId, Peer>>>,
}

impl InMemoryPeerRepository {
    pub fn new() -> Self {
        Self {
            peers: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl Default for InMemoryPeerRepository {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl PeerRepository for InMemoryPeerRepository {
    async fn save_peer(&self, peer: &Peer) -> DomainResult<()> {
        let mut peers = self.peers.write().await;
        peers.insert(peer.id.clone(), peer.clone());
        Ok(())
    }

    async fn find_peer_by_id(&self, id: &PeerId) -> DomainResult<Option<Peer>> {
        let peers = self.peers.read().await;
        Ok(peers.get(id).cloned())
    }

    async fn list_connected_peers(&self) -> DomainResult<Vec<Peer>> {
        let peers = self.peers.read().await;
        let connected_peers: Vec<Peer> = peers
            .values()
            .filter(|peer| peer.is_connected)
            .cloned()
            .collect();
        Ok(connected_peers)
    }

    async fn list_all_peers(&self) -> DomainResult<Vec<Peer>> {
        let peers = self.peers.read().await;
        Ok(peers.values().cloned().collect())
    }

    async fn update_peer_connection_status(
        &self,
        id: &PeerId,
        connected: bool,
    ) -> DomainResult<()> {
        let mut peers = self.peers.write().await;
        if let Some(peer) = peers.get_mut(id) {
            peer.is_connected = connected;
        }
        Ok(())
    }
}

/// The full set of repositories, all sharing one storage backend
pub struct Repositories {
    pub files: Arc<dyn FileRepository>,
    pub transfers: Arc<dyn TransferRepository>,
    pub peers: Arc<dyn PeerRepository>,
}

/// Builder for creating repository instances
pub struct RepositoryBuilder;

impl RepositoryBuilder {
    /// Build the backend named by `CIPHERSTREAM_REPO_BACKEND` (`memory` or `sled`).
    ///
    /// Fails if the backend cannot be opened: falling back to memory would
    /// silently lose data the user asked to persist.
    pub fn build() -> DomainResult<Repositories> {
        match std::env::var("CIPHERSTREAM_REPO_BACKEND").as_deref() {
            Err(_) | Ok("" | "memory") => Ok(Self::in_memory()),
            Ok("sled") => {
                let path = std::env::var("CIPHERSTREAM_DB_PATH")
                    .unwrap_or_else(|_| ".cipherstream_db".to_string());
                Self::sled(path)
            }
            Ok(other) => Err(format!("Unknown CIPHERSTREAM_REPO_BACKEND: {other}").into()),
        }
    }

    /// Non-durable repositories
    pub fn in_memory() -> Repositories {
        Repositories {
            files: Arc::new(InMemoryFileRepository::new()),
            transfers: Arc::new(InMemoryTransferRepository::new()),
            peers: Arc::new(InMemoryPeerRepository::new()),
        }
    }

    /// Durable repositories stored in the sled database at `path`.
    ///
    /// sled locks its directory, so the database is opened once and shared.
    pub fn sled(path: impl AsRef<Path>) -> DomainResult<Repositories> {
        let path = path.as_ref();
        let db = sled::open(path)
            .map_err(|e| format!("Failed to open database {}: {e}", path.display()))?;
        Ok(Repositories {
            files: Arc::new(SledFileRepository::new(&db)?),
            transfers: Arc::new(SledTransferRepository::new(&db)?),
            peers: Arc::new(SledPeerRepository::new(&db)?),
        })
    }
}

/// A sled tree of JSON-encoded entities, accessed off the async runtime
struct JsonTree<T> {
    tree: sled::Tree,
    entity: PhantomData<fn() -> T>,
}

impl<T: Serialize + DeserializeOwned + Send + 'static> JsonTree<T> {
    fn open(db: &sled::Db, name: &str) -> DomainResult<Self> {
        Ok(Self {
            tree: db.open_tree(name)?,
            entity: PhantomData,
        })
    }

    async fn insert(&self, key: &str, value: &T) -> DomainResult<()> {
        let (tree, key, value) = (
            self.tree.clone(),
            key.to_owned(),
            serde_json::to_vec(value)?,
        );
        spawn_blocking(move || tree.insert(key, value)).await??;
        Ok(())
    }

    async fn get(&self, key: &str) -> DomainResult<Option<T>> {
        let (tree, key) = (self.tree.clone(), key.to_owned());
        let value = spawn_blocking(move || tree.get(key)).await??;
        Ok(value.map(|v| serde_json::from_slice(&v)).transpose()?)
    }

    async fn remove(&self, key: &str) -> DomainResult<()> {
        let (tree, key) = (self.tree.clone(), key.to_owned());
        spawn_blocking(move || tree.remove(key)).await??;
        Ok(())
    }

    /// Collect the entities matching `predicate`. Undecodable records are
    /// logged and skipped so that one bad entry cannot hide all the others.
    async fn select(
        &self,
        predicate: impl Fn(&T) -> bool + Send + 'static,
    ) -> DomainResult<Vec<T>> {
        let tree = self.tree.clone();
        spawn_blocking(move || {
            let mut matches = Vec::new();
            for entry in tree.iter() {
                let (key, value) = entry?;
                match serde_json::from_slice(&value) {
                    Ok(entity) if predicate(&entity) => matches.push(entity),
                    Ok(_) => {}
                    Err(e) => warn!(
                        "Skipping corrupt record {}: {e}",
                        String::from_utf8_lossy(&key)
                    ),
                }
            }
            Ok(matches)
        })
        .await?
    }

    /// Atomically modify an entity; does nothing if the key is absent.
    /// `change` may run more than once if another writer races with it.
    async fn update(
        &self,
        key: &str,
        change: impl Fn(&mut T) + Send + 'static,
    ) -> DomainResult<()> {
        let (tree, key) = (self.tree.clone(), key.to_owned());
        spawn_blocking(move || {
            let mut current = tree.get(&key)?;
            while let Some(old) = current {
                let mut entity: T = serde_json::from_slice(&old)?;
                change(&mut entity);
                let new = serde_json::to_vec(&entity)?;
                match tree.compare_and_swap(&key, Some(&old), Some(new))? {
                    Ok(()) => break,
                    Err(conflict) => current = conflict.current,
                }
            }
            Ok(())
        })
        .await?
    }
}

/// Durable repository for files
pub struct SledFileRepository {
    files: JsonTree<File>,
}

impl SledFileRepository {
    pub fn new(db: &sled::Db) -> DomainResult<Self> {
        Ok(Self {
            files: JsonTree::open(db, "files")?,
        })
    }
}

#[async_trait]
impl FileRepository for SledFileRepository {
    async fn save_file(&self, file: &File) -> DomainResult<()> {
        self.files.insert(file.id.as_str(), file).await
    }

    async fn find_file_by_id(&self, id: &FileId) -> DomainResult<Option<File>> {
        self.files.get(id.as_str()).await
    }

    async fn find_files_by_name(&self, name: &str) -> DomainResult<Vec<File>> {
        let name = name.to_owned();
        self.files.select(move |f| f.name.contains(&name)).await
    }

    async fn list_all_files(&self) -> DomainResult<Vec<File>> {
        self.files.select(|_| true).await
    }

    async fn delete_file(&self, id: &FileId) -> DomainResult<()> {
        self.files.remove(id.as_str()).await
    }
}

/// Durable repository for transfers
pub struct SledTransferRepository {
    transfers: JsonTree<Transfer>,
}

impl SledTransferRepository {
    pub fn new(db: &sled::Db) -> DomainResult<Self> {
        Ok(Self {
            transfers: JsonTree::open(db, "transfers")?,
        })
    }
}

#[async_trait]
impl TransferRepository for SledTransferRepository {
    async fn save_transfer(&self, transfer: &Transfer) -> DomainResult<()> {
        self.transfers.insert(transfer.id.as_str(), transfer).await
    }

    async fn find_transfer_by_id(&self, id: &TransferId) -> DomainResult<Option<Transfer>> {
        self.transfers.get(id.as_str()).await
    }

    async fn find_transfers_by_sender(&self, sender: &PeerId) -> DomainResult<Vec<Transfer>> {
        let sender = sender.clone();
        self.transfers.select(move |t| t.sender == sender).await
    }

    async fn find_transfers_by_receiver(&self, receiver: &PeerId) -> DomainResult<Vec<Transfer>> {
        let receiver = receiver.clone();
        self.transfers.select(move |t| t.receiver == receiver).await
    }

    async fn list_active_transfers(&self) -> DomainResult<Vec<Transfer>> {
        self.transfers
            .select(|t| {
                matches!(
                    t.status,
                    TransferStatus::InProgress | TransferStatus::Pending
                )
            })
            .await
    }

    async fn update_transfer_status(
        &self,
        id: &TransferId,
        status: TransferStatus,
    ) -> DomainResult<()> {
        self.transfers
            .update(id.as_str(), move |t| t.status = status.clone())
            .await
    }

    async fn update_transfer_progress(
        &self,
        id: &TransferId,
        progress: TransferProgress,
    ) -> DomainResult<()> {
        self.transfers
            .update(id.as_str(), move |t| t.progress = progress.clone())
            .await
    }
}

/// Durable repository for peers
pub struct SledPeerRepository {
    peers: JsonTree<Peer>,
}

impl SledPeerRepository {
    pub fn new(db: &sled::Db) -> DomainResult<Self> {
        Ok(Self {
            peers: JsonTree::open(db, "peers")?,
        })
    }
}

#[async_trait]
impl PeerRepository for SledPeerRepository {
    async fn save_peer(&self, peer: &Peer) -> DomainResult<()> {
        self.peers.insert(peer.id.as_str(), peer).await
    }

    async fn find_peer_by_id(&self, id: &PeerId) -> DomainResult<Option<Peer>> {
        self.peers.get(id.as_str()).await
    }

    async fn list_connected_peers(&self) -> DomainResult<Vec<Peer>> {
        self.peers.select(|p| p.is_connected).await
    }

    async fn list_all_peers(&self) -> DomainResult<Vec<Peer>> {
        self.peers.select(|_| true).await
    }

    async fn update_peer_connection_status(
        &self,
        id: &PeerId,
        connected: bool,
    ) -> DomainResult<()> {
        self.peers
            .update(id.as_str(), move |p| p.is_connected = connected)
            .await
    }
}
