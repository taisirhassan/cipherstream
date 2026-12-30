//! The files that this node shares.
//!
//! Each one is kept in a file of its own in the data directory, together with its
//! hashes. So nothing has to be read again when the node is restarted.

use super::access::Access;
use super::files::{ChunkHashes, SourceFile, create_private_dir};
use crate::infrastructure::data_dir::DataDir;
use crate::protocol::{ContentId, MAX_RESULTS, Query, SharedFile};
use libp2p::PeerId;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use tracing::warn;

pub const DIR_NAME: &str = "shared";

#[derive(Serialize, Deserialize)]
pub struct IndexedFile {
    pub details: SharedFile,
    pub source: Arc<(SourceFile, ChunkHashes)>,
    pub access: Access,
}

/// All of this can block
pub struct Index {
    dir: Arc<DataDir>,
    /// Only locked for a moment, so that this does not hold up peers
    files: Mutex<HashMap<ContentId, Arc<IndexedFile>>>,
    /// Locked for as long as a change takes, so that memory and disk agree
    changing: Mutex<()>,
}

impl Index {
    pub fn open(dir: Arc<DataDir>) -> io::Result<Self> {
        let path = dir.path().join(DIR_NAME);
        create_private_dir(&path)?;
        let mut files = HashMap::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            // Others are temporary files that were left behind
            let Some(id) = entry.file_name().to_str().and_then(ContentId::from_hex) else {
                continue;
            };
            match read(&entry.path(), id) {
                Ok(file) => {
                    files.insert(id, Arc::new(file));
                }
                // The others are not affected
                Err(e) => warn!("Not sharing {}: {e}", entry.path().display()),
            }
        }
        Ok(Self {
            dir,
            files: Mutex::new(files),
            changing: Mutex::new(()),
        })
    }

    fn files(&self) -> MutexGuard<'_, HashMap<ContentId, Arc<IndexedFile>>> {
        self.files.lock().unwrap()
    }

    /// Share a file from now on, even after a restart. This replaces files with the
    /// same contents, and what was at the same path before, along with who could get
    /// that. So this has to be the canonical path. Fails if the file has changed since it was hashed, or if
    /// `is_wanted` says at the last moment that nobody wants this any more.
    pub fn add(&self, file: IndexedFile, is_wanted: impl FnOnce() -> bool) -> io::Result<()> {
        let contents = postcard::to_allocvec(&file).map_err(io::Error::other)?;
        let prepared = self.dir.temporary_file(&contents)?;
        let (id, path) = (file.details.file, file.source.0.path());
        let _changing = self.changing.lock().unwrap();
        // It took a while to hash it, and a newer version can be shared already
        if !file.source.0.is_unchanged() {
            return Err(io::Error::other("the file has changed"));
        }
        if !is_wanted() {
            return Err(io::Error::other("cancelled"));
        }
        self.remove_now(|other| other.source.0.path() == path && other.details.file != id)?;
        prepared.persist(self.dir.path().join(file_name(id)))?;
        self.files().insert(id, Arc::new(file));
        Ok(())
    }

    /// Stop sharing a file, and return it if there is one that matches
    pub fn remove(
        &self,
        matches: impl Fn(&IndexedFile) -> bool,
    ) -> io::Result<Option<Arc<IndexedFile>>> {
        let _changing = self.changing.lock().unwrap();
        self.remove_now(matches)
    }

    /// Only while `changing` is locked
    fn remove_now(
        &self,
        matches: impl Fn(&IndexedFile) -> bool,
    ) -> io::Result<Option<Arc<IndexedFile>>> {
        let found = self.files().values().find(|file| matches(file)).cloned();
        let Some(file) = found else {
            return Ok(None);
        };
        let id = file.details.file;
        match fs::remove_file(self.dir.path().join(file_name(id))) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(self.files().remove(&id)),
        }
    }

    pub fn get(&self, id: ContentId) -> Option<Arc<IndexedFile>> {
        self.files().get(&id).cloned()
    }

    /// Everything that is shared, sorted by name
    pub fn list(&self) -> Vec<Arc<IndexedFile>> {
        let mut files: Vec<_> = self.files().values().cloned().collect();
        files.sort_by(|a, b| {
            let key = |file: &IndexedFile| (file.details.name.clone(), file.details.file.to_hex());
            key(a).cmp(&key(b))
        });
        files
    }

    /// The files that a peer searches for and can get
    pub fn search(&self, query: &Query, peer: &PeerId) -> Vec<SharedFile> {
        let candidates = match query {
            Query::File(id) => self.get(*id).into_iter().collect(),
            Query::Name(_) => self.list(),
        };
        let found = candidates.into_iter().filter(|file| {
            file.access.allows(peer) && file.details.matches(query) && file.source.0.is_current()
        });
        found
            .take(MAX_RESULTS)
            .map(|file| file.details.clone())
            .collect()
    }
}

fn file_name(id: ContentId) -> String {
    format!("{DIR_NAME}/{}", id.to_hex())
}

fn read(path: &Path, id: ContentId) -> io::Result<IndexedFile> {
    let file: IndexedFile = postcard::from_bytes(&fs::read(path)?).map_err(io::Error::other)?;
    let is_valid = file.source.1.id() == id
        && file.details.file == id
        && file.details.size == file.source.1.size()
        && file.details.publisher().is_some();
    if is_valid {
        Ok(file)
    } else {
        Err(io::Error::other("the file is damaged"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use libp2p::identity::Keypair;
    use std::path::PathBuf;

    fn indexed(key: &Keypair, path: PathBuf) -> IndexedFile {
        let name = path.file_name().unwrap().to_str().unwrap().to_string();
        let source = SourceFile::new(path).unwrap();
        let hashes = source.hash(|_| Ok(())).unwrap();
        IndexedFile {
            details: SharedFile::new(key, hashes.id(), name, hashes.size()).unwrap(),
            source: Arc::new((source, hashes)),
            access: Access::Everyone,
        }
    }

    /// What somebody finds who has no permission of their own
    fn search(index: &Index, query: Query) -> Vec<SharedFile> {
        index.search(&query, &PeerId::random())
    }

    fn names(files: Vec<SharedFile>) -> Vec<String> {
        files.into_iter().map(|file| file.name).collect()
    }

    #[test]
    #[cfg(unix)]
    fn an_outdated_file_does_not_replace_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(DataDir::open(dir.path()).unwrap().into()).unwrap();
        let key = Keypair::generate_ed25519();
        let path = dir.path().join("a.txt");
        fs::write(&path, "old").unwrap();
        let old = indexed(&key, path.clone());
        let modified = fs::metadata(&path).unwrap().modified().unwrap();

        // Both have the same size and time, but they exist together, so that they
        // are different files
        let replacement = dir.path().join("b.txt");
        fs::write(&replacement, "new").unwrap();
        let file = fs::File::options().write(true).open(&replacement).unwrap();
        file.set_modified(modified).unwrap();
        fs::rename(&replacement, &path).unwrap();
        let new = indexed(&key, path);
        let id = new.details.file;
        index.add(new, || true).unwrap();
        assert!(!old.source.0.is_current());
        assert!(index.add(old, || true).is_err());
        assert_eq!(index.list().len(), 1);
        assert!(index.get(id).is_some());
    }

    #[test]
    fn a_restart_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Index::open(DataDir::open(dir.path()).unwrap().into()).unwrap();
        let key = Keypair::generate_ed25519();
        let index = open();
        for name in ["Report.pdf", "photo.jpg", "gone.txt"] {
            let path = dir.path().join(name);
            fs::write(&path, name).unwrap();
            assert!(index.add(indexed(&key, path.clone()), || false).is_err());
            index.add(indexed(&key, path), || true).unwrap();
        }
        let cancelled = dir.path().join("cancelled");
        fs::write(&cancelled, "cancelled").unwrap();
        assert!(index.add(indexed(&key, cancelled), || false).is_err());
        let removed = search(&index, Query::Name("gone".into())).remove(0).file;
        let remove = || index.remove(|file| file.details.file == removed);
        assert_eq!(remove().unwrap().unwrap().details.name, "gone.txt");
        assert!(remove().unwrap().is_none());

        // Only the latest version at a path is shared, even if an earlier one comes
        // back
        let path = dir.path().join("photo.jpg");
        let earlier = dir.path().join("earlier.jpg");
        fs::rename(&path, &earlier).unwrap();
        fs::write(&path, "new photo").unwrap();
        index.add(indexed(&key, path.clone()), || true).unwrap();
        assert_eq!(index.list().len(), 2);
        fs::rename(&earlier, &path).unwrap();
        assert_eq!(
            names(search(&index, Query::Name(String::new()))),
            ["Report.pdf"]
        );
        index.add(indexed(&key, path), || true).unwrap();
        // Nothing is left of those that were cancelled or replaced
        let count = |dir| fs::read_dir(dir).unwrap().count();
        assert_eq!(count(dir.path().join(DIR_NAME)), 2);
        drop(index);

        let index = open();
        assert_eq!(index.list().len(), 2);
        let all = search(&index, Query::Name(String::new()));
        assert_eq!(names(all), ["Report.pdf", "photo.jpg"]);
        let found = search(&index, Query::Name("rePORT".into()));
        let id = found[0].file;
        assert_eq!(names(found), ["Report.pdf"]);
        assert_eq!(names(search(&index, Query::File(id))), ["Report.pdf"]);
        let (source, hashes) = &*index.get(id).unwrap().source;
        let chunk = source.read_chunk(hashes, 0).unwrap();
        assert_eq!(chunk.unwrap(), b"Report.pdf");

        // Nobody can get this one any more, but our user should know about it
        fs::write(dir.path().join("Report.pdf"), "changed").unwrap();
        assert!(search(&index, Query::File(id)).is_empty());
        assert_eq!(index.list().len(), 2);

        // A damaged one does not affect the other
        fs::write(dir.path().join(file_name(id)), "x").unwrap();
        drop(index);
        let index = open();
        assert_eq!(index.list().len(), 1);
    }

    #[test]
    fn files_that_others_may_not_get_do_not_count_as_results() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(DataDir::open(dir.path()).unwrap().into()).unwrap();
        let key = Keypair::generate_ed25519();
        let friend = PeerId::random();
        for i in 0..=MAX_RESULTS {
            let path = dir.path().join(format!("{i:03}"));
            fs::write(&path, i.to_string()).unwrap();
            let mut file = indexed(&key, path);
            if i < MAX_RESULTS {
                file.access = Access::Only([friend].into());
            }
            index.add(file, || true).unwrap();
        }
        let all = || Query::Name(String::new());
        assert_eq!(index.search(&all(), &friend).len(), MAX_RESULTS);
        // Those come first, but must not take up the place of what everybody can get
        assert_eq!(names(search(&index, all())), [MAX_RESULTS.to_string()]);
    }
}
