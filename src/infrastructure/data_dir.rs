use crate::core::traits::DomainResult;
use libp2p::identity::Keypair;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;
use tracing::info;

/// The folder in which a node keeps its state, locked while this exists.
///
/// Two nodes with the same folder would have the same identity, and overwrite
/// each other's files.
pub struct DataDir {
    path: PathBuf,
    _lock: File,
}

impl DataDir {
    /// Lock the folder, creating it if necessary
    pub fn open(path: impl Into<PathBuf>) -> DomainResult<Self> {
        let path = path.into();
        let in_dir = |e: io::Error| format!("Failed to use data directory {}: {e}", path.display());
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path).map_err(in_dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.join("node.lock"))
            .map_err(in_dir)?;
        match lock.try_lock() {
            Ok(()) => Ok(Self { path, _lock: lock }),
            Err(TryLockError::WouldBlock) => Err(format!(
                "Another node is already running in {}. A second one needs its own --data-dir",
                path.display()
            )
            .into()),
            Err(TryLockError::Error(e)) => Err(in_dir(e).into()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The identity of this node, which is created on first use.
    ///
    /// An unusable one is an error. Replacing it would change the peer ID, by
    /// which other peers know and trust this node.
    pub fn identity(&self) -> DomainResult<Keypair> {
        let path = self.path.join("identity.key");
        let failed = |e: &dyn std::fmt::Display| format!("Failed to use {}: {e}", path.display());
        match File::open(&path) {
            Ok(file) => {
                let key = read_private(file).map_err(|e| failed(&e))?;
                Ok(Keypair::from_protobuf_encoding(&key).map_err(|e| failed(&e))?)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let key = Keypair::generate_ed25519();
                self.temporary_file(&key.to_protobuf_encoding()?)
                    // This is the only file that must not get lost
                    .and_then(|file| file.as_file().sync_all().map(|()| file))
                    // Unlike `persist`, this fails if there is a file after all
                    .and_then(|file| Ok(file.persist_noclobber(&path)?))
                    .map_err(|e| failed(&e))?;
                info!("Created a new identity in {}", path.display());
                Ok(key)
            }
            Err(e) => Err(failed(&e).into()),
        }
    }

    /// Write a file that only the current user can read. It either has the old
    /// or the new contents, even if this is interrupted. It can still get damaged
    /// if the power fails.
    pub(crate) fn write_private(&self, name: &str, contents: &[u8]) -> io::Result<()> {
        self.temporary_file(contents)?
            .persist(self.path.join(name))?;
        Ok(())
    }

    /// Prepare a file that only the current user can read. It can be moved to
    /// anywhere in this directory, and is deleted otherwise.
    pub(crate) fn temporary_file(&self, contents: &[u8]) -> io::Result<NamedTempFile> {
        let mut file = NamedTempFile::new_in(&self.path)?;
        file.write_all(contents)?;
        Ok(file)
    }
}

/// Read a file, unless other users can do so too
fn read_private(mut file: File) -> io::Result<Vec<u8>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if file.metadata()?.permissions().mode() & 0o077 != 0 {
            return Err(io::Error::other(
                "other users can access it. If it is still secret, make it private with chmod 600",
            ));
        }
    }
    let mut contents = Vec::new();
    file.read_to_end(&mut contents)?;
    Ok(contents)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_identity_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let first = DataDir::open(dir.path()).unwrap().identity().unwrap();
        let second = DataDir::open(dir.path()).unwrap().identity().unwrap();
        assert_eq!(first.public(), second.public());
    }

    #[test]
    fn a_damaged_identity_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = DataDir::open(dir.path()).unwrap();
        data_dir.write_private("identity.key", b"damaged").unwrap();
        assert!(data_dir.identity().is_err());
        let key = fs::read(dir.path().join("identity.key")).unwrap();
        assert_eq!(key, b"damaged");
    }

    #[cfg(unix)]
    #[test]
    fn the_identity_has_to_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let data_dir = DataDir::open(dir.path().join("new")).unwrap();
        data_dir.identity().unwrap();

        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let key = data_dir.path().join("identity.key");
        assert_eq!(mode(data_dir.path()), 0o700);
        assert_eq!(mode(&key), 0o600);

        fs::set_permissions(&key, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(data_dir.identity().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_link_to_a_missing_identity_is_not_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("identity.key");
        // For example to a drive that is not plugged in
        std::os::unix::fs::symlink(dir.path().join("missing"), &key).unwrap();
        assert!(DataDir::open(dir.path()).unwrap().identity().is_err());
        assert!(key.is_symlink());
    }

    #[test]
    fn a_folder_is_used_by_one_node_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let node = DataDir::open(dir.path()).unwrap();
        assert!(DataDir::open(dir.path()).is_err());
        drop(node);
        assert!(DataDir::open(dir.path()).is_ok());
    }
}
