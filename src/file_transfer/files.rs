//! Reading files to send, and writing the ones we receive. All of this blocks.

use super::types::{CHUNK_SIZE, ContentId, MAX_FILE_SIZE};
use ring::digest::{Context, SHA256, digest};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, Metadata, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tempfile::TempPath;
#[cfg(unix)]
use tracing::warn;

type Hash = [u8; 32];

/// How many hashes fit in a chunk
const HASHES_PER_PAGE: usize = CHUNK_SIZE / size_of::<Hash>();

/// Leaves room for the number that is added to a name that is taken
const MAX_NAME_SIZE: usize = 240;

/// How long to keep what we have of a file that is not sent any more
const ABANDONED_AFTER: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// Where files are kept until they are complete
const PARTIAL_DIR: &str = ".cipherstream-partial";

/// The hash of each chunk of a file
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkHashes {
    size: u64,
    hashes: Vec<Hash>,
}

impl ChunkHashes {
    fn of_file(
        file: &mut File,
        mut progress: impl FnMut(u64) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut hashes = Vec::new();
        let mut size = 0;
        let mut chunk = Vec::with_capacity(CHUNK_SIZE);
        loop {
            chunk.clear();
            let len = file.take(CHUNK_SIZE as u64).read_to_end(&mut chunk)?;
            if len == 0 {
                return Ok(Self { size, hashes });
            }
            hashes.push(hash(&chunk));
            size += len as u64;
            if size > MAX_FILE_SIZE {
                return Err(io::Error::other("the file is too large"));
            }
            progress(size)?;
        }
    }

    /// Put together the pages that were received for a file of this size.
    /// Whether they are right only shows in [`Self::id`].
    pub fn from_pages(size: u64, pages: &[Vec<u8>]) -> Option<Self> {
        let mut hashes: Vec<Hash> = Vec::new();
        for page in pages {
            let (page, rest) = page.as_chunks();
            if !rest.is_empty() {
                return None;
            }
            hashes.extend(page);
        }
        (hashes.len() == chunk_count(size)).then_some(Self { size, hashes })
    }

    pub fn page_count(size: u64) -> usize {
        chunk_count(size).div_ceil(HASHES_PER_PAGE)
    }

    pub fn page(&self, page: usize) -> Option<Vec<u8>> {
        self.hashes
            .chunks(HASHES_PER_PAGE)
            .nth(page)
            .map(|hashes| hashes.as_flattened().to_vec())
    }

    pub fn id(&self) -> ContentId {
        let mut context = Context::new(&SHA256);
        context.update(b"cipherstream file\0");
        context.update(&self.size.to_be_bytes());
        context.update(self.hashes.as_flattened());
        ContentId(finish(context))
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// The size of a chunk, if the file has that many
    pub fn chunk_size(&self, index: usize) -> Option<usize> {
        let start = index as u64 * CHUNK_SIZE as u64;
        (index < self.hashes.len()).then(|| (self.size - start).min(CHUNK_SIZE as u64) as usize)
    }

    pub fn matches(&self, index: usize, chunk: &[u8]) -> bool {
        self.chunk_size(index) == Some(chunk.len()) && self.hashes[index] == hash(chunk)
    }
}

fn chunk_count(size: u64) -> usize {
    size.div_ceil(CHUNK_SIZE as u64) as usize
}

fn hash(data: &[u8]) -> Hash {
    let hash = digest(&SHA256, data);
    hash.as_ref().try_into().expect("SHA-256 has 32 bytes")
}

fn finish(context: Context) -> Hash {
    let hash = context.finish();
    hash.as_ref().try_into().expect("SHA-256 has 32 bytes")
}

/// A file that our user wants to send, as it is when this is created. If it is
/// changed or replaced after that, nobody has agreed to send what it is then.
///
/// It is not kept open, as there can be more of them than a process may open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceFile {
    path: PathBuf,
    version: Version,
}

/// Tells apart different files, and most versions of the same one
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Version {
    size: u64,
    modified: Option<SystemTime>,
    /// Can be another one after the computer was restarted, so it is not stored
    #[serde(skip)]
    inode: Option<(u64, u64)>,
}

impl Version {
    fn of(metadata: &Metadata) -> Self {
        // Not known to every file system. Those before 1970 cannot be stored.
        let modified = metadata.modified().ok();
        let modified = modified.filter(|modified| *modified >= SystemTime::UNIX_EPOCH);
        Self {
            size: metadata.len(),
            modified,
            inode: Some(inode(metadata)),
        }
    }
}

#[cfg(unix)]
fn inode(metadata: &Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (metadata.dev(), metadata.ino())
}

/// The standard library does not offer more than when a file was created
#[cfg(windows)]
fn inode(metadata: &Metadata) -> (u64, u64) {
    use std::os::windows::fs::MetadataExt;
    (metadata.creation_time(), 0)
}

/// Files are only told apart by their size and time
#[cfg(not(any(unix, windows)))]
fn inode(_: &Metadata) -> (u64, u64) {
    (0, 0)
}

impl SourceFile {
    pub fn new(path: PathBuf) -> io::Result<Self> {
        let metadata = fs::metadata(&path)?;
        if !metadata.is_file() {
            return Err(io::Error::other("not a file"));
        }
        let version = Version::of(&metadata);
        Ok(Self { path, version })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn size(&self) -> u64 {
        self.version.size
    }

    /// Whether the file seems to be there as it was. This is only a hint, unlike
    /// what [`Self::read_chunk`] returns: if [`Self`] was stored in the meantime, it
    /// can be another file with the same size and time.
    pub fn is_current(&self) -> bool {
        self.current().is_some()
    }

    /// The file as it is now, if [`Self::is_current`]. From then on, another one with
    /// the same size and time is noticed.
    pub fn current(&self) -> Option<Self> {
        let current = Self::new(self.path.clone()).ok()?;
        let mut version = current.version.clone();
        version.inode = self.version.inode.and(version.inode);
        (version == self.version).then_some(current)
    }

    /// The same, but this is never true if [`Self`] was stored
    pub fn is_unchanged(&self) -> bool {
        self.version.inode.is_some() && self.is_current()
    }

    /// Whether the file was changed less than this long ago
    pub fn is_recent(&self, age: Duration) -> bool {
        let modified = self.version.modified;
        modified.is_some_and(|modified| modified.elapsed().is_ok_and(|elapsed| elapsed < age))
    }

    /// Hash the file. This calls `progress` with the number of bytes read so far,
    /// and ends if that fails.
    pub fn hash(&self, progress: impl FnMut(u64) -> io::Result<()>) -> io::Result<ChunkHashes> {
        let mut file = File::open(&self.path)?;
        self.check(&file)?;
        let hashes = ChunkHashes::of_file(&mut file, progress)?;
        // Something may have written to it in the meantime
        self.check(&file)?;
        Ok(hashes)
    }

    fn check(&self, file: &File) -> io::Result<()> {
        if Version::of(&file.metadata()?) == self.version {
            Ok(())
        } else {
            Err(io::Error::other("the file has changed"))
        }
    }

    /// Read one chunk, or `None` if it is not what was hashed
    pub fn read_chunk(&self, hashes: &ChunkHashes, index: usize) -> io::Result<Option<Vec<u8>>> {
        let mut chunk = vec![0; hashes.chunk_size(index).unwrap_or_default()];
        let mut file = File::open(&self.path)?;
        file.seek(SeekFrom::Start(index as u64 * CHUNK_SIZE as u64))?;
        match file.read_exact(&mut chunk) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
            result => result?,
        }
        Ok(hashes.matches(index, &chunk).then_some(chunk))
    }
}

/// The directory where received files go.
///
/// Until a file is complete, it is kept apart in a hidden directory, and named
/// after its contents. So if the transfer is interrupted, we find what we have
/// already. That directory is locked while this exists, as another node would
/// interfere with our files. Other users have no access to it.
pub struct Downloads {
    dir: PathBuf,
    partial: PathBuf,
    lock: Mutex<File>,
}

impl Downloads {
    /// Fails with [`io::ErrorKind::WouldBlock`] if another node uses the directory
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let partial = dir.join(PARTIAL_DIR);
        create_private_dir(&partial)?;
        let lock = open_or_create(&partial.join("lock"))?;
        lock.try_lock()?;
        let downloads = Self {
            dir,
            partial,
            lock: Mutex::new(lock),
        };
        downloads.discard_abandoned()?;
        Ok(downloads)
    }

    /// Whether this was used before. Otherwise it can be where a drive belongs that is
    /// not connected.
    pub fn is_in(dir: &Path) -> bool {
        dir.join(PARTIAL_DIR).is_dir()
    }

    /// Delete files that nothing was added to for so long that nobody is going to
    /// continue them
    pub fn discard_abandoned(&self) -> io::Result<()> {
        self.discard_if(|_, metadata| {
            let age = metadata.modified()?.elapsed().unwrap_or_default();
            Ok(age > ABANDONED_AFTER)
        })
    }

    /// Delete what was received of all files that are not `needed`
    pub fn discard_others(&self, needed: &HashSet<ContentId>) -> io::Result<()> {
        self.discard_if(|id, _| Ok(!needed.contains(&id)))
    }

    fn discard_if(
        &self,
        is_useless: impl Fn(ContentId, Metadata) -> io::Result<bool>,
    ) -> io::Result<()> {
        // Not while one of them is being continued
        let _lock = self.lock.lock().unwrap();
        for entry in fs::read_dir(&self.partial)? {
            let entry = entry?;
            // If somebody has put something else here, it is not ours to delete
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(ContentId::from_hex) else {
                continue;
            };
            let metadata = entry.metadata();
            if metadata.and_then(|m| is_useless(id, m)).unwrap_or(false) {
                // Trying again next time is good enough
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(())
    }

    fn partial_path(&self, id: ContentId) -> PathBuf {
        self.partial.join(id.to_hex())
    }

    /// Open a file to add to it. From now on it is not abandoned.
    fn open_partial(&self, id: ContentId) -> io::Result<File> {
        let _lock = self.lock.lock().unwrap();
        let path = self.partial_path(id);
        // Writing to it would change another file as well
        if fs::symlink_metadata(&path).is_ok_and(|metadata| is_link(&metadata)) {
            fs::remove_file(&path)?;
        }
        let file = open_or_create(&path)?;
        file.set_modified(SystemTime::now())?;
        Ok(file)
    }

    /// Delete what was received of a file, if anything
    pub fn discard(&self, id: ContentId) -> io::Result<()> {
        fs::remove_file(self.partial_path(id))
    }

    /// Delete the file if nothing was received of it
    pub fn discard_empty(&self, id: ContentId) -> io::Result<()> {
        if fs::symlink_metadata(self.partial_path(id))?.len() == 0 {
            self.discard(id)?;
        }
        Ok(())
    }
}

/// Create a directory that only our user can access, if there is none
pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    match builder.create(path) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }

    // It could lead to files that have nothing to do with us
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        let error = format!("{} is not a directory", path.display());
        return Err(io::Error::other(error));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        // SAFETY: this only returns a number
        if metadata.uid() != unsafe { libc::geteuid() } {
            let error = format!("{} belongs to another user", path.display());
            return Err(io::Error::other(error));
        }
        if metadata.mode() & 0o077 != 0 {
            // This can fail, or do nothing: some file systems have no permissions,
            // such as those of most USB drives. Then nothing that is stored there
            // is private, whatever we do.
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            if fs::symlink_metadata(path)?.mode() & 0o077 != 0 {
                warn!(
                    "Other users may be able to change files in {}",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

/// Create or open a file, but not where a symbolic link leads
fn open_or_create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NOFOLLOW);
    options.open(path)
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(unix)]
    if metadata.is_file() && std::os::unix::fs::MetadataExt::nlink(metadata) > 1 {
        return true;
    }
    metadata.is_symlink()
}

/// A file that is being received. There may only be one with the same contents
/// at a time.
pub struct PartialFile {
    file: File,
    hashes: ChunkHashes,
    downloads: Arc<Downloads>,
}

impl PartialFile {
    /// Create or continue a file, returning the chunks that are still missing.
    /// This calls `progress` with the number of bytes that are there, and ends if
    /// that fails.
    pub fn open(
        downloads: Arc<Downloads>,
        hashes: ChunkHashes,
        mut progress: impl FnMut(u64) -> io::Result<()>,
    ) -> io::Result<(Self, Vec<usize>)> {
        let mut file = downloads.open_partial(hashes.id())?;
        let mut chunk = Vec::with_capacity(CHUNK_SIZE);
        let mut missing = Vec::new();
        let mut done = 0;
        for index in 0..hashes.hashes.len() {
            chunk.clear();
            (&mut file)
                .take(CHUNK_SIZE as u64)
                .read_to_end(&mut chunk)?;
            if hashes.matches(index, &chunk) {
                done += chunk.len() as u64;
            } else {
                missing.push(index);
            }
            progress(done)?;
        }
        let partial = Self {
            file,
            hashes,
            downloads,
        };
        Ok((partial, missing))
    }

    pub fn hashes(&self) -> &ChunkHashes {
        &self.hashes
    }

    /// Add a chunk, which has to match its hash
    pub fn write(&mut self, index: usize, chunk: &[u8]) -> io::Result<()> {
        debug_assert!(self.hashes.matches(index, chunk));
        let start = index as u64 * CHUNK_SIZE as u64;
        self.file.seek(SeekFrom::Start(start))?;
        self.file.write_all(chunk)
    }

    /// The file is complete, and now has to be moved to where it belongs. Dropping
    /// what this returns deletes it.
    fn complete(self) -> io::Result<(TempPath, Metadata)> {
        // Cuts off anything that was there before
        self.file.set_len(self.hashes.size)?;
        self.file.sync_all()?;
        let partial = self.downloads.partial_path(self.hashes.id());
        let metadata = self.file.metadata()?;
        #[cfg(unix)]
        if inode(&fs::symlink_metadata(&partial)?) != inode(&metadata) {
            return Err(io::Error::other("somebody has replaced the file"));
        }
        Ok((TempPath::try_from_path(partial)?, metadata))
    }

    /// Move the complete file to `path`, where there must be nothing except for
    /// `replaced`. Otherwise this fails with [`io::ErrorKind::AlreadyExists`].
    pub fn finish_at(self, path: PathBuf, replaced: Option<&SourceFile>) -> io::Result<SourceFile> {
        let (partial, metadata) = self.complete()?;
        let version = Version::of(&metadata);
        let result = match replaced {
            Some(file) if file.is_unchanged() => partial.persist(&path),
            _ => partial.persist_noclobber(&path),
        };
        match result {
            Ok(()) => Ok(SourceFile { path, version }),
            Err(e) => {
                // Dropping it would delete the file
                let _ = e.path.keep();
                Err(e.error)
            }
        }
    }

    /// Give the complete file its name, or if that is taken, a similar one.
    /// Returns where it is.
    pub fn finish(self, name: &str) -> io::Result<PathBuf> {
        let dir = self.downloads.dir.clone();
        let (mut partial, _) = self.complete()?;
        let mut number = 0;
        loop {
            let path = dir.join(numbered(name, number));
            match partial.persist_noclobber(&path) {
                Ok(()) => return Ok(path),
                Err(e) if e.error.kind() == io::ErrorKind::AlreadyExists => {
                    partial = e.path;
                    number += 1;
                }
                Err(e) => {
                    // Dropping it would delete the file
                    let _ = e.path.keep();
                    return Err(e.error);
                }
            }
        }
    }
}

/// `photo.jpg`, then `photo (1).jpg`, and so on
fn numbered(name: &str, number: u32) -> String {
    if number == 0 {
        return name.to_string();
    }
    match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() => format!("{stem} ({number}).{extension}"),
        _ => format!("{name} ({number})"),
    }
}

/// Check that a name from another peer stays inside the download directory, and
/// is what it looks like
pub fn check_name(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
        Err("not a file name")
    } else if name.len() > MAX_NAME_SIZE {
        Err("the file name is too long")
    } else if name.contains(is_deceptive) {
        Err("the file name contains invisible characters")
    } else if cfg!(windows) && !is_windows_name(name) {
        Err("the file name is not possible on Windows")
    } else {
        Ok(())
    }
}

/// Characters that can change how text is displayed: control characters, which a
/// terminal may obey, and those that change the direction of the text
fn is_deceptive(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn is_windows_name(name: &str) -> bool {
    // These refer to devices, whatever the extension
    let device = name.split('.').next().unwrap_or_default().trim_end();
    let device = device.to_ascii_uppercase();
    let numbered = |prefix| {
        device.strip_prefix(prefix).is_some_and(|n: &str| {
            let mut n = n.chars();
            // Those with superscript digits exist as well
            matches!(n.next(), Some('1'..='9' | '¹' | '²' | '³')) && n.next().is_none()
        })
    };
    !(name.contains(['<', '>', ':', '"', '|', '?', '*'])
        || name.ends_with(['.', ' '])
        || matches!(&device[..], "CON" | "PRN" | "AUX" | "NUL")
        || numbered("COM")
        || numbered("LPT"))
}

/// Make text from another peer safe to show
pub fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !is_deceptive(*c))
        .take(200)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    /// A file of a bit more than two chunks
    fn sample() -> Vec<u8> {
        (0..2 * CHUNK_SIZE + 5).map(|i| (i % 251) as u8).collect()
    }

    fn hashes_of(data: &[u8]) -> ChunkHashes {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, data).unwrap();
        let source = SourceFile::new(path).unwrap();
        source.hash(|_| Ok(())).unwrap()
    }

    fn open_downloads(dir: &Path) -> Arc<Downloads> {
        Downloads::open(dir.into()).unwrap().into()
    }

    fn open_partial(downloads: &Arc<Downloads>, data: &[u8]) -> (PartialFile, Vec<usize>) {
        PartialFile::open(downloads.clone(), hashes_of(data), |_| Ok(())).unwrap()
    }

    /// The names of the files in a directory, except for the lock
    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap();
        let names = entries.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.filter(|name| name != "lock").collect();
        names.sort();
        names
    }

    #[test]
    fn contents_have_one_id() {
        let data = sample();
        assert_eq!(hashes_of(&data).id(), hashes_of(&data).id());
        let mut other = data.clone();
        other[CHUNK_SIZE] ^= 1;
        assert_ne!(hashes_of(&data).id(), hashes_of(&other).id());
        assert_ne!(hashes_of(&data).id(), hashes_of(&data[1..]).id());
        assert_ne!(hashes_of(b"").id(), hashes_of(b"\0").id());
    }

    #[test]
    fn hashes_can_be_sent_in_pages() {
        for size in [0, 1, HASHES_PER_PAGE, HASHES_PER_PAGE + 1] {
            let hashes = ChunkHashes {
                size: (size * CHUNK_SIZE) as u64,
                hashes: (0..size).map(|i| hash(&i.to_be_bytes())).collect(),
            };
            let count = ChunkHashes::page_count(hashes.size);
            let pages: Vec<_> = (0..count).map(|page| hashes.page(page).unwrap()).collect();
            assert!(hashes.page(count).is_none());
            assert!(pages.iter().all(|page| page.len() <= CHUNK_SIZE));
            assert_eq!(ChunkHashes::from_pages(hashes.size, &pages), Some(hashes));
        }
        assert!(ChunkHashes::from_pages(1, &[vec![0; 31]]).is_none());
        assert!(ChunkHashes::from_pages(1, &[vec![0; 33]]).is_none());
        assert!(ChunkHashes::from_pages(1, &[vec![0; 64]]).is_none());
    }

    #[test]
    fn an_interrupted_file_is_continued() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = open_downloads(dir.path());
        let data = sample();
        let chunks: Vec<_> = data.chunks(CHUNK_SIZE).collect();

        let (mut partial, missing) = open_partial(&downloads, &data);
        assert_eq!(missing, [0, 1, 2]);
        // Out of order, so there is a gap before it
        partial.write(1, chunks[1]).unwrap();
        // As if we were stopped in the middle of writing
        partial.file.seek(SeekFrom::Start(0)).unwrap();
        partial.file.write_all(&chunks[0][..10]).unwrap();
        drop(partial);

        let (mut partial, missing) = open_partial(&downloads, &data);
        assert_eq!(missing, [0, 2]);
        partial.write(0, chunks[0]).unwrap();
        partial.write(2, chunks[2]).unwrap();
        let path = partial.finish("file.bin").unwrap();
        assert_eq!(path, dir.path().join("file.bin"));
        assert_eq!(fs::read(path).unwrap(), data);
        assert!(names(&downloads.partial).is_empty());
    }

    #[test]
    fn only_abandoned_files_are_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = open_downloads(dir.path());
        let create = |path: PathBuf, age| {
            let file = File::create(path).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        let old = ABANDONED_AFTER + Duration::from_secs(60);
        let recent = ABANDONED_AFTER - Duration::from_secs(60);
        let [abandoned, continued] = [hashes_of(b"a").id(), hashes_of(b"b").id()];
        create(downloads.partial_path(abandoned), old);
        create(downloads.partial_path(continued), recent);
        create(downloads.partial.join("precious"), old);
        create(dir.path().join("photo.jpg"), old);

        // While somebody uses the directory, nobody else can
        let error = Downloads::open(dir.path().into()).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::WouldBlock);
        assert_eq!(names(&downloads.partial).len(), 3);
        drop(downloads);
        let downloads = open_downloads(dir.path());
        let left = [continued.to_hex(), "precious".into()];
        assert_eq!(names(&downloads.partial), left);
        assert!(dir.path().join("photo.jpg").exists());

        // Continuing one counts, even if nothing was added yet
        create(downloads.partial_path(continued), old);
        downloads.open_partial(continued).unwrap();
        downloads.discard_abandoned().unwrap();
        assert_eq!(names(&downloads.partial), left);
        // Unless there is nothing to continue
        downloads.discard_empty(continued).unwrap();
        assert_eq!(names(&downloads.partial), ["precious"]);
    }

    #[cfg(unix)]
    #[test]
    fn links_do_not_lead_to_other_files() {
        use std::os::unix::fs::{MetadataExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let precious = dir.path().join("precious");
        fs::write(&precious, b"precious").unwrap();

        let elsewhere = dir.path().join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        let downloads = dir.path().join("downloads");
        fs::create_dir(&downloads).unwrap();
        let partial = downloads.join(".cipherstream-partial");
        symlink(&elsewhere, &partial).unwrap();
        assert!(Downloads::open(downloads.clone()).is_err());
        fs::remove_file(&partial).unwrap();

        // Also if it was not us who created it
        fs::create_dir(&partial).unwrap();
        let downloads = open_downloads(&downloads);
        assert_eq!(fs::metadata(&partial).unwrap().mode() & 0o777, 0o700);

        let path = downloads.partial_path(hashes_of(b"hello").id());
        let link: [fn(&Path, &Path) -> io::Result<()>; 2] =
            [|a, b| symlink(a, b), |a, b| fs::hard_link(a, b)];
        for link in link {
            link(&precious, &path).unwrap();
            let (mut partial, _) = open_partial(&downloads, b"hello");
            partial.write(0, b"hello").unwrap();
            let received = partial.finish("a.txt").unwrap();
            assert!(!received.is_symlink());
            assert_eq!(fs::read(received).unwrap(), b"hello");
            assert_eq!(fs::read(&precious).unwrap(), b"precious");
        }

        // What we have not verified is not published
        let (mut partial, _) = open_partial(&downloads, b"hello");
        partial.write(0, b"hello").unwrap();
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"HELLO").unwrap();
        assert!(partial.finish("b.txt").is_err());
        assert!(!downloads.dir.join("b.txt").exists());
    }

    #[test]
    fn only_what_was_hashed_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let data = sample();
        fs::write(&path, &data).unwrap();
        let source = SourceFile::new(path.clone()).unwrap();
        let hashes = source.hash(|_| Ok(())).unwrap();
        for (index, chunk) in data.chunks(CHUNK_SIZE).enumerate() {
            let read = source.read_chunk(&hashes, index).unwrap();
            assert!(read.unwrap() == chunk);
        }
        let mut changed = data.clone();
        changed[CHUNK_SIZE] ^= 1;
        fs::write(&path, &changed[..2 * CHUNK_SIZE]).unwrap();
        assert!(source.read_chunk(&hashes, 0).unwrap().is_some());
        assert!(source.read_chunk(&hashes, 1).unwrap().is_none());
        assert!(source.read_chunk(&hashes, 2).unwrap().is_none());
        fs::remove_file(&path).unwrap();
        assert!(source.read_chunk(&hashes, 0).is_err());
    }

    #[test]
    fn only_what_was_selected_is_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, b"selected").unwrap();
        let source = SourceFile::new(path.clone()).unwrap();
        // Of the same size, so that only its age or the file itself differs
        let other = dir.path().join("other");
        fs::write(&other, b"replaced").unwrap();
        fs::rename(&other, &path).unwrap();
        assert!(source.hash(|_| Ok(())).is_err());

        let source = SourceFile::new(path.clone()).unwrap();
        let written_to = |_| fs::write(&path, b"changed while hashing");
        assert!(source.hash(written_to).is_err());
        assert!(SourceFile::new(dir.path().into()).is_err());
    }

    #[test]
    fn long_work_can_be_ended() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        fs::write(&path, sample()).unwrap();
        let mut calls = 0;
        let mut progress = |_| {
            calls += 1;
            Err(io::Error::other("enough"))
        };
        let source = SourceFile::new(path).unwrap();
        assert!(source.hash(&mut progress).is_err());
        let downloads = open_downloads(dir.path());
        assert!(PartialFile::open(downloads, hashes_of(&sample()), &mut progress).is_err());
        assert_eq!(calls, 2);
    }

    #[test]
    fn existing_files_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = open_downloads(dir.path());
        fs::write(dir.path().join("file.bin"), b"precious").unwrap();
        for name in ["file (1).bin", "file (2).bin"] {
            let (partial, missing) = open_partial(&downloads, b"");
            assert!(missing.is_empty());
            let path = partial.finish("file.bin").unwrap();
            assert_eq!(path, dir.path().join(name));
        }
        let precious = fs::read(dir.path().join("file.bin")).unwrap();
        assert_eq!(precious, b"precious");
        // Nor is the directory for incomplete files
        let (partial, _) = open_partial(&downloads, b"");
        let name = downloads.partial.file_name().unwrap().to_str().unwrap();
        let path = partial.finish(name).unwrap();
        assert_ne!(path, downloads.partial);

        assert_eq!(numbered(".profile", 1), ".profile (1)");
        assert_eq!(numbered("README", 2), "README (2)");
    }

    #[test]
    #[cfg(unix)]
    fn only_the_known_version_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = open_downloads(dir.path());
        let path = dir.path().join("file");
        fs::write(&path, b"known").unwrap();
        let known = SourceFile::new(path.clone()).unwrap();
        // It has the same size and time
        let other = dir.path().join("other");
        fs::write(&other, b"other").unwrap();
        let file = File::options().write(true).open(&other).unwrap();
        file.set_modified(known.version.modified.unwrap()).unwrap();
        fs::rename(&other, &path).unwrap();

        let (partial, _) = open_partial(&downloads, b"");
        let error = partial.finish_at(path.clone(), Some(&known)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"other");
        let known = SourceFile::new(path.clone()).unwrap();
        let (partial, _) = open_partial(&downloads, b"");
        let placed = partial.finish_at(path.clone(), Some(&known)).unwrap();
        assert!(placed.is_unchanged());
        assert_eq!(fs::read(&path).unwrap(), b"");
    }

    #[test]
    fn failing_to_name_a_file_does_not_delete_it() {
        let dir = tempfile::tempdir().unwrap();
        let downloads = open_downloads(dir.path());
        let (partial, _) = open_partial(&downloads, b"");
        assert!(partial.finish("missing/file.bin").is_err());
        assert_eq!(names(&downloads.partial).len(), 1);
    }

    #[test]
    fn names_cannot_leave_the_directory_or_deceive() {
        for name in ["a.txt", ".hidden", "ünï cödé 日本.txt", "a..b"] {
            assert_eq!(check_name(name), Ok(()), "{name}");
        }
        let long = "x".repeat(MAX_NAME_SIZE + 1);
        for name in ["", ".", "..", "/etc/passwd", "../a", "a\\b", &long] {
            assert!(check_name(name).is_err(), "{name}");
        }
        for name in ["a\0", "a\nb", "\x1b[2Jcleared", "gpj.\u{202e}exe"] {
            assert!(check_name(name).is_err(), "{name:?}");
            assert_eq!(check_name(&printable(name)), Ok(()));
        }

        for name in ["CON", "nul.txt", "com1.log", "a:b", "a.", "a?"] {
            assert!(!is_windows_name(name), "{name}");
        }
        for name in ["console", "a.txt", "COM", "com10", "com0", "COMA.txt"] {
            assert!(is_windows_name(name), "{name}");
        }
    }
}
