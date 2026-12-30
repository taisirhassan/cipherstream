//! Sharing files with some peers, or with everybody. They find them with `search`,
//! and then request them, see `answering`.

use super::super::access::Access;
use super::super::files::SourceFile;
use super::super::index::IndexedFile;
use super::{Transfers, blocking};
use crate::core::DomainResult;
use crate::protocol::{ContentId, SharedFile, check_name, printable};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A file that we share
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OwnFile {
    /// The ID that others need to get it
    pub file: String,
    pub name: String,
    pub size: u64,
    pub publisher: String,
    pub path: String,
    pub access: Access,
    /// Otherwise it was changed or removed, so nobody can get it
    pub available: bool,
}

impl OwnFile {
    pub(super) fn new(file: &IndexedFile) -> Self {
        let IndexedFile {
            details,
            source,
            access,
        } = file;
        // The index only has files with one
        let publisher = details.publisher().map(|peer| peer.to_string());
        Self {
            file: details.file.to_hex(),
            name: details.name.clone(),
            size: details.size,
            publisher: publisher.unwrap_or_default(),
            path: source.0.path().display().to_string(),
            access: access.clone(),
            available: source.0.is_current(),
        }
    }
}

impl Transfers {
    /// Share a file with whoever `access` allows, until it is changed or removed.
    /// Sharing it again changes who can get it. If this is dropped before it returns,
    /// nothing has changed, unless that has happened just then.
    pub async fn share(&self, path: PathBuf, access: Access) -> DomainResult<OwnFile> {
        if path.to_str().is_none() {
            return Err("The path is not valid Unicode".into());
        }
        let name = path.file_name().and_then(|name| name.to_str());
        let name = name.ok_or("The path does not lead to a file")?.to_string();
        let failed = |e: io::Error| format!("Cannot share {}: {e}", printable(&name));
        check_name(&name).map_err(|e| failed(io::Error::other(e)))?;

        // Reading a large file takes long, so end that if nobody waits for it
        let waiting = Arc::new(());
        let waiting_for = Arc::downgrade(&waiting);
        let is_waiting = move || waiting_for.strong_count() > 0;
        let (shared, file_name) = (self.shared.clone(), name.clone());
        let share = blocking(move || {
            let source = SourceFile::new(fs::canonicalize(path)?)?;
            let hashes = source.hash(|_| match is_waiting() {
                true => Ok(()),
                false => Err(io::Error::other("cancelled")),
            })?;
            let key = shared.data_dir.identity().map_err(io::Error::other)?;
            let file = IndexedFile {
                details: SharedFile::new(&key, hashes.id(), file_name, hashes.size())?,
                source: Arc::new((source, hashes)),
                access,
            };
            let own = OwnFile::new(&file);
            shared.index.add(file, is_waiting)?;
            Ok(own)
        });
        Ok(share.await.map_err(failed)?)
    }

    /// Stop sharing a file, given by its ID or its path. Whoever is just getting it
    /// has to get the rest from somebody else.
    pub async fn unshare(&self, file: &str) -> DomainResult<OwnFile> {
        let (index, wanted) = (self.shared.index.clone(), file.to_string());
        let remove = blocking(move || {
            if let Some(id) = ContentId::from_hex(&wanted) {
                return index.remove(|file| file.details.file == id);
            }
            for path in listed_as(Path::new(&wanted))? {
                let removed = index.remove(|file| file.source.0.path() == path)?;
                if removed.is_some() {
                    return Ok(removed);
                }
            }
            Ok(None)
        });
        let removed = remove.await?;
        let removed = removed.ok_or_else(|| format!("{file} is not shared"))?;
        Ok(blocking(move || Ok(OwnFile::new(&removed))).await?)
    }

    /// The files that we share, sorted by name
    pub async fn shared(&self) -> DomainResult<Vec<OwnFile>> {
        let index = self.shared.index.clone();
        let list = move || Ok(index.list().iter().map(|file| OwnFile::new(file)).collect());
        Ok(blocking(list).await?)
    }
}

/// The paths by which a file can be listed that our user means by `path`. First
/// without following a link, as it can lead to another file by now.
fn listed_as(path: &Path) -> io::Result<Vec<PathBuf>> {
    let path = std::path::absolute(path)?;
    let in_directory = || {
        let directory = fs::canonicalize(path.parent()?).ok()?;
        Some(directory.join(path.file_name()?))
    };
    let resolved = [in_directory(), fs::canonicalize(&path).ok()];
    let resolved: Vec<_> = resolved.into_iter().flatten().collect();
    Ok([vec![path], resolved].concat())
}
