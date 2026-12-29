//! How nodes tell each other about the files that they share.

use super::{ContentId, MAX_FILE_SIZE, Query, check_name};
use libp2p::{
    PeerId,
    identity::{Keypair, PublicKey},
};
use serde::{Deserialize, Serialize};
use std::io;

/// What somebody says about a file, signed by them. Others can pass it on along
/// with the file, and it is still certain who has published it.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SharedFile {
    pub file: ContentId,
    pub name: String,
    pub size: u64,
    public_key: Vec<u8>,
    signature: Vec<u8>,
}

impl SharedFile {
    pub fn new(key: &Keypair, file: ContentId, name: String, size: u64) -> io::Result<Self> {
        check_name(&name).map_err(io::Error::other)?;
        let mut shared = Self {
            file,
            name,
            size,
            public_key: key.public().encode_protobuf(),
            signature: Vec::new(),
        };
        shared.signature = key.sign(&shared.message()?).map_err(io::Error::other)?;
        Ok(shared)
    }

    /// What is signed
    fn message(&self) -> io::Result<Vec<u8>> {
        let details = (
            "cipherstream shared file",
            &self.file,
            &self.name,
            self.size,
        );
        postcard::to_allocvec(&details).map_err(io::Error::other)
    }

    /// Who has published the file, or nothing if this is not valid
    pub fn publisher(&self) -> Option<PeerId> {
        if check_name(&self.name).is_err() || self.size > MAX_FILE_SIZE {
            return None;
        }
        let key = PublicKey::try_decode_protobuf(&self.public_key).ok()?;
        let is_valid = key.verify(&self.message().ok()?, &self.signature);
        is_valid.then(|| key.to_peer_id())
    }

    pub fn matches(&self, query: &Query) -> bool {
        match query {
            Query::Name(text) => self.name.to_lowercase().contains(&text.to_lowercase()),
            Query::File(file) => self.file == *file,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_publisher_says_cannot_be_changed() {
        let key = Keypair::generate_ed25519();
        let file = ContentId([1; 32]);
        let shared = SharedFile::new(&key, file, "a.txt".into(), 5).unwrap();
        assert_eq!(shared.publisher(), Some(key.public().to_peer_id()));

        let other_key = Keypair::generate_ed25519().public().encode_protobuf();
        for changed in [
            SharedFile {
                name: "b.txt".into(),
                ..shared.clone()
            },
            SharedFile {
                size: 6,
                ..shared.clone()
            },
            SharedFile {
                file: ContentId([2; 32]),
                ..shared.clone()
            },
            SharedFile {
                public_key: other_key,
                ..shared.clone()
            },
        ] {
            assert_eq!(changed.publisher(), None);
        }
        // Even if it is signed
        assert!(SharedFile::new(&key, file, "../a.txt".into(), 5).is_err());
        let too_large = SharedFile::new(&key, file, "a.txt".into(), MAX_FILE_SIZE + 1);
        assert_eq!(too_large.unwrap().publisher(), None);
    }
}
