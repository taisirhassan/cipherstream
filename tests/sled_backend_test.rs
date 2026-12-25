use cipherstream::core::domain::*;
use cipherstream::infrastructure::{Repositories, RepositoryBuilder};
use std::time::SystemTime;

fn transfer() -> Transfer {
    let now = SystemTime::now();
    Transfer {
        id: TransferId::new(),
        file: File {
            id: FileId::new(),
            name: "report.pdf".into(),
            size: 10,
            hash: "00".into(),
            path: "/tmp/report.pdf".into(),
            created_at: now,
            modified_at: None,
        },
        sender: PeerId::new("alice".into()),
        receiver: PeerId::new("bob".into()),
        status: TransferStatus::Pending,
        progress: TransferProgress::new(10, 1),
        started_at: now,
        completed_at: None,
    }
}

#[tokio::test]
async fn every_repository_survives_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let transfer = transfer();
    let peer = Peer {
        id: PeerId::new("bob".into()),
        addresses: vec![],
        last_seen: SystemTime::now(),
        is_connected: false,
    };

    {
        let Repositories {
            files,
            transfers,
            peers,
        } = RepositoryBuilder::sled(dir.path()).unwrap();
        files.save_file(&transfer.file).await.unwrap();
        transfers.save_transfer(&transfer).await.unwrap();
        peers.save_peer(&peer).await.unwrap();
        peers
            .update_peer_connection_status(&peer.id, true)
            .await
            .unwrap();
    }

    let Repositories {
        files,
        transfers,
        peers,
    } = RepositoryBuilder::sled(dir.path()).unwrap();
    assert_eq!(files.find_files_by_name("report").await.unwrap().len(), 1);
    assert_eq!(transfers.list_active_transfers().await.unwrap().len(), 1);
    assert_eq!(peers.list_connected_peers().await.unwrap().len(), 1);

    transfers
        .update_transfer_status(&transfer.id, TransferStatus::Cancelled)
        .await
        .unwrap();
    assert!(transfers.list_active_transfers().await.unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_updates_do_not_overwrite_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let transfers = RepositoryBuilder::sled(dir.path()).unwrap().transfers;

    for _ in 0..100 {
        let transfer = transfer();
        transfers.save_transfer(&transfer).await.unwrap();

        // Each changes its own field of the same record
        let (repo, id) = (transfers.clone(), transfer.id.clone());
        let status = tokio::spawn(async move {
            repo.update_transfer_status(&id, TransferStatus::Cancelled)
                .await
        });
        let (repo, id) = (transfers.clone(), transfer.id.clone());
        let progress = tokio::spawn(async move {
            repo.update_transfer_progress(&id, TransferProgress::new(99, 9))
                .await
        });
        status.await.unwrap().unwrap();
        progress.await.unwrap().unwrap();

        let stored = transfers.find_transfer_by_id(&transfer.id).await.unwrap();
        let stored = stored.unwrap();
        assert!(matches!(stored.status, TransferStatus::Cancelled));
        assert_eq!(stored.progress.total_bytes, 99);
    }
}

#[tokio::test]
async fn an_unusable_database_is_an_error() {
    let file = tempfile::NamedTempFile::new().unwrap();
    assert!(RepositoryBuilder::sled(file.path()).is_err());
}
