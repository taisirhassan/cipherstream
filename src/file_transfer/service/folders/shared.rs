//! Keeps the list of a folder that we share up to date.

use super::super::super::access::Access;
use super::super::super::folders::{Contents, Files, Scan, Source, Stored, scan, write_listing};
use super::super::blocking;
use super::{FolderHandle, FolderState, check_dir, interval_after};
use crate::protocol::ContentId;
use std::collections::HashMap;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::time::Instant;

/// A folder that we share, as its task knows it
pub(super) struct SharedFolder {
    handle: FolderHandle,
    name: String,
    dir: PathBuf,
    files: Arc<Files>,
    access: Access,
    /// Whether others get what is in `files`
    is_published: bool,
}

impl SharedFolder {
    pub(super) fn new(
        handle: FolderHandle,
        name: String,
        dir: PathBuf,
        files: Arc<Files>,
        access: Access,
    ) -> Self {
        Self {
            handle,
            name,
            dir,
            files,
            access,
            is_published: false,
        }
    }

    pub(super) async fn run(mut self) {
        loop {
            let start = Instant::now();
            if let Err(e) = self.check().await {
                self.handle.set_state(FolderState::Failed(e.to_string()));
            }
            let interval = interval_after(start.elapsed());
            self.handle.wait_to_check(interval).await;
        }
    }

    /// Look for changes, and if there are any, let others get them
    async fn check(&mut self) -> io::Result<()> {
        let found = self.scan().await?;
        self.is_published &= !found.changed;
        let is_published = self.is_published;
        self.handle.update(|entry| {
            entry.folder.skipped = found.skipped;
            if is_published {
                entry.folder.state = FolderState::Ready;
            }
        });
        if !is_published {
            self.files = Arc::new(found.files);
            self.publish().await?;
            self.is_published = true;
        }
        Ok(())
    }

    async fn scan(&self) -> io::Result<Scan> {
        let (dir, known) = (self.dir.clone(), self.files.clone());
        let (data_dir, wanted) = (
            self.handle.shared.data_dir.clone(),
            self.handle.wanted.clone(),
        );
        blocking(move || {
            check_dir(&dir, data_dir.path())?;
            scan(&dir, &known, || wanted.strong_count() > 0)
        })
        .await
    }

    /// Store the files and make a list of them, which others get from then on
    async fn publish(&self) -> io::Result<()> {
        let stored = Stored {
            name: self.name.clone(),
            dir: self.dir.clone(),
            contents: Contents::Shared {
                files: self.files.clone(),
                access: self.access.clone(),
            },
        };
        let (files, shared) = (self.files.clone(), self.handle.shared.clone());
        let wanted = self.handle.wanted.clone();
        let publish = blocking(move || {
            let listing = write_listing(&files)?;
            let store = &shared.folders.store;
            store.save(&stored, &wanted)?;
            // Last, as this replaces the one that others may be getting
            let listing = store.save_listing(&stored, &listing, &wanted)?;
            Ok((stored, listing))
        });
        let (stored, listing) = publish.await?;
        let (id, size) = (listing.1.id(), listing.1.size());
        let mut sources = contents_of(&self.files);
        sources.insert(id, Arc::new(listing));
        self.handle.update(|entry| {
            entry.stored = stored;
            entry.sources = sources;
            entry.listing = Some((id, size));
            entry.folder.files = self.files.len();
            entry.folder.size = self.files.values().map(|source| source.1.size()).sum();
            entry.folder.done = entry.folder.size;
            entry.folder.state = FolderState::Ready;
        });
        Ok(())
    }
}

fn contents_of(files: &Files) -> HashMap<ContentId, Arc<Source>> {
    let files = files.values();
    files.map(|file| (file.1.id(), file.clone())).collect()
}
