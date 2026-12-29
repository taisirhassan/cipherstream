//! Gets the files that are missing in a copy, and puts them there.

use super::super::super::fetch::{Chunks, FetchError, Sources};
use super::super::super::files::{Downloads, PartialFile, SourceFile};
use super::super::super::folders::{Listed, create_parents};
use super::super::blocking;
use super::{FolderHandle, check_dir};
use crate::protocol::{DataReply, DataRequest, MAX_COPIED};
use futures::stream::{self, Stream, StreamExt};
use libp2p::PeerId;
use std::collections::{HashMap, HashSet};
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// Why a copy is not up to date
pub(super) enum Problem {
    /// Nothing else can be done for now
    Fatal(String),
    /// Our user has changed the file just now, so it has to be compared again
    Changed,
    /// Other files may still work
    File(String),
}

impl Problem {
    pub(super) fn of_storage(error: io::Error) -> Self {
        Self::Fatal(format!("failed to store files: {error}"))
    }

    fn of_file(path: &str, error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::AlreadyExists => Self::Changed,
            // It is the same for all others
            io::ErrorKind::StorageFull | io::ErrorKind::ReadOnlyFilesystem => {
                Self::of_storage(error)
            }
            _ => Self::File(format!("{path}: {error}")),
        }
    }
}

impl From<FetchError> for Problem {
    fn from(error: FetchError) -> Self {
        Self::File(error.to_string())
    }
}

/// A file that a copy does not have
pub(super) struct Missing {
    pub(super) file: Listed,
    /// An earlier version that is there
    pub(super) replaced: Option<SourceFile>,
}

/// Gets files for a copy in `dir` from the peer that shares the folder
pub(super) struct Getter {
    pub(super) handle: FolderHandle,
    pub(super) name: String,
    pub(super) dir: PathBuf,
    pub(super) peer: PeerId,
    pub(super) downloads: Arc<Downloads>,
}

impl Getter {
    /// Get files, several at a time. Returns where each one is once it is there.
    pub(super) fn get_all(
        &self,
        missing: Vec<Missing>,
    ) -> impl Stream<Item = (Listed, Result<SourceFile, Problem>)> {
        // Those with the same contents one after another, as they would use the same
        // temporary file
        let mut groups: Vec<Vec<Missing>> = Vec::new();
        let mut group_of = HashMap::new();
        for missing in missing {
            let group = *group_of.entry(missing.file.file).or_insert(groups.len());
            if group == groups.len() {
                groups.push(Vec::new());
            }
            groups[group].push(missing);
        }
        let get = move |Missing { file, replaced }| async move {
            let result = self.get(&file, replaced).await;
            (file, result)
        };
        let get_group = move |group| stream::iter(group).then(get).boxed();
        stream::iter(groups)
            .map(get_group)
            .flatten_unordered(MAX_COPIED)
    }

    async fn get(
        &self,
        file: &Listed,
        replaced: Option<SourceFile>,
    ) -> Result<SourceFile, Problem> {
        // Never closed
        let _permit = self.handle.shared.folders.downloads.acquire().await;
        let partial = self.fetch(file).await?;
        let placed = self.place(partial, file.clone(), replaced).await;
        placed.map_err(|e| Problem::of_file(&file.path, e))
    }

    async fn fetch(&self, file: &Listed) -> Result<PartialFile, Problem> {
        let failed = |e: io::Error| Problem::of_file(&file.path, e);
        let fetch_failed = |e: FetchError| Problem::File(format!("{}: {e}", file.path));

        let (network, mut bad) = (self.handle.shared.network.clone(), HashSet::new());
        let mut sources = Sources::new(network, file.file, vec![self.peer], &mut bad);
        let hashes = match sources.hashes(|_| file.size).await {
            Ok(hashes) => hashes,
            Err(e) => return Err(self.check_peer(fetch_failed(e)).await),
        };
        let downloads = self.downloads.clone();
        let open = blocking(move || PartialFile::open(downloads, hashes, |_| Ok(())));
        let (mut partial, missing) = open.await.map_err(failed)?;
        let missing_size = missing
            .iter()
            .map(|index| partial.hashes().chunk_size(*index));
        let mut done = file.size - missing_size.flatten().sum::<usize>() as u64;
        self.handle.update(|entry| entry.folder.done += done);

        let mut chunks = Chunks::new(sources, missing);
        loop {
            let (index, chunk) = match chunks.next(partial.hashes(), done).await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => return Ok(partial),
                Err(e) => return Err(self.check_peer(fetch_failed(e)).await),
            };
            let size = chunk.len() as u64;
            let write = blocking(move || partial.write(index, &chunk).map(|()| partial));
            partial = write.await.map_err(failed)?;
            done += size;
            self.handle.update(|entry| entry.folder.done += size);
        }
    }

    /// Put a complete file where it belongs, unless there is something else than
    /// `replaced`
    async fn place(
        &self,
        partial: PartialFile,
        file: Listed,
        replaced: Option<SourceFile>,
    ) -> io::Result<SourceFile> {
        let FolderHandle { shared, wanted, .. } = self.handle.clone();
        let dir = self.dir.clone();
        blocking(move || {
            // This goes on even if the task is stopped, so whoever does that waits
            let _placing = shared.folders.placing.read().unwrap();
            if wanted.strong_count() == 0 {
                return Err(io::Error::other("cancelled"));
            }
            // Getting the file can have taken long
            check_dir(&dir, shared.data_dir.path())?;
            let path = create_parents(&dir, &file)?;
            partial.finish_at(path, replaced.as_ref())
        })
        .await
    }

    /// Find out if other files are going to fail as well, as the peer went away
    async fn check_peer(&self, problem: Problem) -> Problem {
        let request = DataRequest::Folder(self.name.clone());
        let network = &self.handle.shared.network;
        match network.request_data(self.peer, request).await {
            Ok(DataReply::Folder { .. }) => problem,
            Ok(_) => Problem::Fatal("the peer does not share this folder any more".into()),
            Err(e) => Problem::Fatal(e.to_string()),
        }
    }
}
