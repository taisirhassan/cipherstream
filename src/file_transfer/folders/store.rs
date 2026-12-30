//! Remembers the folders when the node is restarted.

use super::super::access::Access;
use super::super::files::{SourceFile, create_private_dir};
use super::{Coming, Copies, Files, Source, cancelled};
use crate::infrastructure::data_dir::DataDir;
use crate::infrastructure::network::peer_id_of;
use libp2p::{Multiaddr, PeerId};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use tracing::warn;

pub const DIR_NAME: &str = "folders";

/// A folder as it is remembered when the node is restarted
#[derive(Clone, Serialize, Deserialize)]
pub struct Stored {
    pub name: String,
    /// Canonical
    pub dir: PathBuf,
    pub contents: Contents,
}

#[derive(Clone, Serialize, Deserialize)]
pub enum Contents {
    /// We share it
    Shared { files: Arc<Files>, access: Access },
    /// It is a copy of what a peer shares
    Copy {
        /// Where the peer can be found, including its ID
        addr: Multiaddr,
        files: Arc<Copies>,
        /// What we are getting. If the node is killed, some of it can be in the copy
        /// already, but not in `files`.
        coming: Arc<Coming>,
    },
}

impl Stored {
    pub fn is_copy(&self) -> bool {
        matches!(self.contents, Contents::Copy { .. })
    }

    /// Who shares the folder, if this is a copy
    pub fn peer(&self) -> Option<PeerId> {
        match &self.contents {
            Contents::Shared { .. } => None,
            Contents::Copy { addr, .. } => peer_id_of(addr),
        }
    }

    /// Who can get the folder, if we share it. Nobody can get it from us if it is a
    /// copy.
    pub fn access(&self) -> Option<&Access> {
        match &self.contents {
            Contents::Shared { access, .. } => Some(access),
            Contents::Copy { .. } => None,
        }
    }

    /// The names of our own files about this folder
    fn file_name(&self) -> String {
        let kind = if self.is_copy() { "copy" } else { "shared" };
        format!("{DIR_NAME}/{kind}-{}", self.dir_id())
    }

    fn listing_name(&self) -> String {
        format!("{DIR_NAME}/listing-{}", self.dir_id())
    }

    fn dir_id(&self) -> String {
        hex::encode(digest(&SHA256, self.dir.as_os_str().as_encoded_bytes()))
    }
}

/// Keeps the folders in the data directory. Only those that are still wanted, which
/// is as long as somebody has the other end of `wanted`, so that one that was
/// removed does not come back.
pub struct FolderStore {
    dir: Arc<DataDir>,
    changing: Mutex<()>,
}

impl FolderStore {
    pub fn open(dir: Arc<DataDir>) -> io::Result<(Self, Vec<Stored>)> {
        let path = dir.path().join(DIR_NAME);
        create_private_dir(&path)?;
        let mut folders = Vec::new();
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let name = format!("{DIR_NAME}/{}", entry.file_name().to_string_lossy());
            if name.starts_with(&format!("{DIR_NAME}/listing-")) {
                continue;
            }
            match read_stored(&entry.path()) {
                Ok(stored) if Stored::file_name(&stored) == name => folders.push(stored),
                Ok(_) => warn!("Ignoring {name}, as it has the wrong name"),
                // The others are not affected
                Err(e) => warn!("Ignoring the folder in {name}: {e}"),
            }
        }
        folders.sort_by(|a, b| a.dir.cmp(&b.dir));
        let changing = Mutex::new(());
        Ok((Self { dir, changing }, folders))
    }

    pub fn save(&self, stored: &Stored, wanted: &Weak<()>) -> io::Result<()> {
        let contents = postcard::to_allocvec(stored).map_err(io::Error::other)?;
        self.write(&stored.file_name(), &contents, wanted)
    }

    /// Store the list of a folder, so that it can be read like any other file
    pub fn save_listing(
        &self,
        stored: &Stored,
        listing: &[u8],
        wanted: &Weak<()>,
    ) -> io::Result<Source> {
        let name = stored.listing_name();
        self.write(&name, listing, wanted)?;
        let source = SourceFile::new(self.dir.path().join(name))?;
        let hashes = source.hash(|_| Ok(()))?;
        Ok((source, hashes))
    }

    fn write(&self, name: &str, contents: &[u8], wanted: &Weak<()>) -> io::Result<()> {
        let _changing = self.changing.lock().unwrap();
        if wanted.strong_count() == 0 {
            return Err(cancelled());
        }
        self.dir.write_private(name, contents)
    }

    /// Forget a folder that is not wanted any more. This does not change what is in
    /// it.
    pub fn remove(&self, stored: &Stored) -> io::Result<()> {
        let _changing = self.changing.lock().unwrap();
        let remove = |name| match fs::remove_file(self.dir.path().join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        remove(stored.file_name())?;
        if stored.is_copy() {
            return Ok(());
        }
        // Nobody gets this any more, so it only takes up some space
        let _ = remove(stored.listing_name());
        Ok(())
    }
}

fn read_stored(path: &Path) -> io::Result<Stored> {
    postcard::from_bytes(&fs::read(path)?).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{put, scan_all};
    use super::super::write_listing;
    use super::*;
    use crate::protocol::CHUNK_SIZE;
    use std::time::{Duration, SystemTime};

    #[test]
    fn folders_are_remembered_until_they_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = tempfile::tempdir().unwrap();
        put(folder.path(), "a.bin", &vec![1; CHUNK_SIZE + 1]);
        put(folder.path(), "ancient", b"");
        let ancient = folder.path().join("ancient");
        let ancient = fs::File::options().write(true).open(ancient).unwrap();
        let before_1970 = SystemTime::UNIX_EPOCH - Duration::from_secs(1000);
        ancient.set_modified(before_1970).unwrap();
        let files = scan_all(folder.path(), &Files::new()).files;
        let open = || FolderStore::open(DataDir::open(dir.path()).unwrap().into()).unwrap();
        let stored = |contents| Stored {
            name: "folder".into(),
            dir: folder.path().into(),
            contents,
        };
        let friends = Access::Only([PeerId::random(), PeerId::random()].into());
        let shared = stored(Contents::Shared {
            files: Arc::new(files.clone()),
            access: friends.clone(),
        });
        let peer = PeerId::random();
        let addr = Multiaddr::from(std::net::Ipv4Addr::LOCALHOST);
        let copy = stored(Contents::Copy {
            addr: addr.with_p2p(peer).unwrap(),
            files: Arc::default(),
            coming: Arc::default(),
        });
        let wanted = Arc::new(());
        let (store, folders) = open();
        assert!(folders.is_empty());
        for stored in [&shared, &copy] {
            store.save(stored, &Arc::downgrade(&wanted)).unwrap();
        }
        let listing = write_listing(&files).unwrap();
        let listing = store.save_listing(&shared, &listing, &Arc::downgrade(&wanted));
        assert!(listing.unwrap().0.is_current());
        fs::write(dir.path().join(DIR_NAME).join("copy-damaged"), "x").unwrap();
        drop(store);

        let (store, folders) = open();
        assert_eq!(folders.len(), 2);
        for stored in folders {
            assert_eq!(stored.peer(), stored.is_copy().then_some(peer));
            if let Contents::Shared { files, access } = stored.contents {
                assert!(!scan_all(folder.path(), &files).changed);
                assert_eq!(access, friends);
            }
        }
        // What is saved too late does not come back
        let late = Arc::downgrade(&wanted);
        drop(wanted);
        for stored in [&shared, &copy] {
            store.remove(stored).unwrap();
            assert!(store.save(stored, &late).is_err());
        }
        drop(store);
        assert!(open().1.is_empty());
        let left = fs::read_dir(dir.path().join(DIR_NAME)).unwrap().count();
        assert_eq!(left, 1);
    }
}
