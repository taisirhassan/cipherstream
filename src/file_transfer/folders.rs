//! Folders that other nodes keep a copy of. All of this blocks.
//!
//! A node that shares a folder makes a list of its files, which others get like any
//! other file. They compare it with their copy, and get what is missing or outdated.
//!
//! A copy never loses anything that our user has made: a file is only replaced if it
//! is still what we have put there, and none are ever deleted.

mod store;

pub use self::store::{Contents, DIR_NAME, FolderStore, Stored};
use super::files::{ChunkHashes, SourceFile};
use crate::protocol::{ContentId, MAX_FILE_SIZE, check_name};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

/// Limits for the list of a folder, which has to fit in memory
const MAX_FILES: usize = 100_000;
pub const MAX_LISTING_SIZE: u64 = 64 * 1024 * 1024;
const MAX_PATH_SIZE: usize = 1024;

/// A file that was changed just now is probably still being written
const SETTLE: Duration = Duration::from_secs(2);

pub type Source = (SourceFile, ChunkHashes);

/// The files of a folder that we share, by their paths in it
pub type Files = BTreeMap<String, Arc<Source>>;

/// What is in a copy of a folder, by the paths in it
pub type Copies = BTreeMap<String, Copied>;

/// Files that are going to be in a copy, by the paths in it
pub type Coming = BTreeMap<String, Listed>;

/// A file as it is listed by the node that shares the folder
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Listed {
    /// In the folder, with `/` between the names on every system
    pub path: String,
    pub file: ContentId,
    pub size: u64,
}

/// What we know about a file in a copy
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Copied {
    source: SourceFile,
    file: ContentId,
    /// It is a version that was shared, so that it can be replaced by a newer one
    ours: bool,
}

impl Copied {
    /// A file that we have just put there
    pub fn new(source: SourceFile, file: ContentId) -> Self {
        let ours = true;
        Self { source, file, ours }
    }

    pub fn source(&self) -> &SourceFile {
        &self.source
    }
}

/// Check that a path from another peer stays inside the folder. Hidden files are not
/// part of it on either side: many of them are secret, or are run by something.
fn check_path(path: &str) -> Result<(), &'static str> {
    if path.len() > MAX_PATH_SIZE {
        return Err("the path is too long");
    }
    path.split('/').try_for_each(|name| {
        check_name(name)?;
        if is_hidden(name) {
            return Err("the file is hidden");
        }
        Ok(())
    })
}

fn is_hidden(name: &str) -> bool {
    name.starts_with('.')
}

fn cancelled() -> io::Error {
    io::Error::other("cancelled")
}

/// What there is to share in a folder
#[derive(Default)]
pub struct Scan {
    pub files: Files,
    /// Files and directories that we cannot read, or whose names are not usable
    pub skipped: usize,
    /// Whether this is something else than before
    pub changed: bool,
}

/// Find and hash all files in a folder, except for hidden ones and links. This takes
/// over those of `known` that are still the same. Fails once `is_wanted` says that
/// nobody waits for it.
pub fn scan(dir: &Path, known: &Files, is_wanted: impl Fn() -> bool) -> io::Result<Scan> {
    let mut scan = Scan::default();
    let mut is_empty = true;
    let mut waiting = vec![(dir.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = waiting.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            // Otherwise it would seem to be empty
            Err(e) if prefix.is_empty() => return Err(e),
            Err(e) => {
                debug!("Not sharing {}: {e}", dir.display());
                scan.skipped += 1;
                continue;
            }
        };
        for entry in entries {
            if !is_wanted() {
                return Err(cancelled());
            }
            let entry = entry?;
            // Otherwise it was deleted just now
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let name = entry.file_name();
            if is_hidden(&name.to_string_lossy()) || !(kind.is_file() || kind.is_dir()) {
                continue;
            }
            let path = name.to_str().map(|name| format!("{prefix}{name}"));
            let Some(path) = path.filter(|path| check_path(path).is_ok()) else {
                scan.skipped += 1;
                continue;
            };
            if kind.is_dir() {
                waiting.push((entry.path(), format!("{path}/")));
                continue;
            }
            is_empty = false;
            let known = known.get(&path);
            if let Some((source, current)) = known.and_then(|s| Some((s, s.0.current()?))) {
                // After a restart, this knows more than what was stored
                let source = match source.0 == current {
                    true => source.clone(),
                    false => Arc::new((current, source.1.clone())),
                };
                scan.files.insert(path, source);
            } else {
                match read(entry.path(), &is_wanted) {
                    Ok(Some(source)) => {
                        scan.files.insert(path, Arc::new(source));
                        scan.changed = true;
                    }
                    // Next time
                    Ok(None) => {}
                    Err(e) => {
                        debug!("Not sharing {}: {e}", entry.path().display());
                        scan.skipped += 1;
                    }
                }
            }
            if scan.files.len() > MAX_FILES {
                let error = format!("there are more than {MAX_FILES} files in it");
                return Err(io::Error::other(error));
            }
        }
    }
    // Copies keep what was in it anyway, and everything would have to be hashed again
    // when a drive is back
    if is_empty && !known.is_empty() {
        let error = "all of its files are gone. This goes on once there are some";
        return Err(io::Error::other(error));
    }
    // If one was replaced by another, that is new
    scan.changed |= scan.files.len() != known.len();
    Ok(scan)
}

/// Hash a file, unless somebody seems to be writing to it
fn read(path: PathBuf, is_wanted: impl Fn() -> bool) -> io::Result<Option<Source>> {
    let source = SourceFile::new(path)?;
    if source.is_recent(SETTLE) {
        return Ok(None);
    }
    let hashes = source.hash(|_| is_wanted().then_some(()).ok_or_else(cancelled))?;
    Ok(Some((source, hashes)))
}

/// The list that others get. It only depends on what is in the folder.
pub fn write_listing(files: &Files) -> io::Result<Vec<u8>> {
    let files = files.iter().map(|(path, source)| Listed {
        path: path.clone(),
        file: source.1.id(),
        size: source.1.size(),
    });
    let files: Vec<_> = files.collect();
    let listing = postcard::to_allocvec(&files).map_err(io::Error::other)?;
    if listing.len() as u64 > MAX_LISTING_SIZE {
        return Err(io::Error::other("the names of its files are too long"));
    }
    Ok(listing)
}

/// Read a list from another peer. Also returns how many files are left out because
/// we cannot have them, for example since their names are not possible here.
pub fn read_listing(listing: &[u8]) -> Option<(Vec<Listed>, usize)> {
    let mut files: Vec<Listed> = postcard::from_bytes(listing).ok()?;
    if files.len() > MAX_FILES {
        return None;
    }
    let count = files.len();
    let mut seen = HashSet::new();
    files.retain(|listed| {
        let is_usable = check_path(&listed.path).is_ok() && listed.size <= MAX_FILE_SIZE;
        is_usable && seen.insert(listed.path.clone())
    });
    let unusable = count - files.len();
    Some((files, unusable))
}

/// How a file in a copy compares to what is listed
#[derive(Debug)]
pub enum Comparison {
    Same(Copied),
    Missing,
    /// This is an earlier version that may be replaced
    Outdated(Copied),
    /// Our user has put something else there, which stays. Set if we know what.
    Kept(Option<Copied>),
}

/// Compare a file in the copy in `dir`. This only reads it if that is the only way
/// to tell. `known` is what we knew about it before, and `coming` is the version that
/// we were going to put there. We may have done so without taking note of it.
pub fn compare(
    dir: &Path,
    listed: &Listed,
    known: Option<&Copied>,
    coming: Option<&Listed>,
    is_wanted: impl Fn() -> bool,
) -> io::Result<Comparison> {
    let mut path = dir.to_path_buf();
    let mut names = listed.path.split('/').peekable();
    while let Some(name) = names.next() {
        path.push(name);
        let kind = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata.file_type(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Comparison::Missing),
            Err(e) => return Err(e),
        };
        let is_right = match names.peek() {
            Some(_) => kind.is_dir(),
            None => kind.is_file(),
        };
        // A link could lead anywhere
        if !is_right {
            return Ok(Comparison::Kept(None));
        }
    }

    let copied = match known {
        // Our user could have changed it without this showing. That does not matter
        // unless it is going to be replaced.
        Some(known) if known.source.is_current() && (known.file == listed.file || !known.ours) => {
            known.clone()
        }
        _ => {
            let source = SourceFile::new(path)?;
            let known = known.filter(|known| known.ours);
            let known = known.map(|known| (known.file, known.source.size()));
            let coming = coming.map(|coming| (coming.file, coming.size));
            let mut earlier = known.into_iter().chain(coming);
            let same_size = |(_, size)| size == source.size();
            if source.size() != listed.size && !earlier.clone().any(same_size) {
                return Ok(Comparison::Kept(None));
            }
            let hashes = source.hash(|_| is_wanted().then_some(()).ok_or_else(cancelled))?;
            let file = hashes.id();
            // Nobody has changed more than its date
            let ours = earlier.any(|(earlier, _)| earlier == file);
            Copied { source, file, ours }
        }
    };
    Ok(if copied.file == listed.file {
        let ours = true;
        Comparison::Same(Copied { ours, ..copied })
    } else if copied.ours {
        Comparison::Outdated(copied)
    } else {
        Comparison::Kept(Some(copied))
    })
}

/// Find those of `paths` that are neither listed nor in the copy in `dir`, so that
/// there is no reason to remember them
pub fn find_gone<'a>(
    dir: &Path,
    listed: &[Listed],
    paths: impl Iterator<Item = &'a String>,
) -> Vec<String> {
    let listed: HashSet<_> = listed.iter().map(|listed| &listed.path).collect();
    let is_gone = |path: &&String| {
        use io::ErrorKind::{NotADirectory, NotFound};
        let file = || fs::symlink_metadata(dir.join(path));
        !listed.contains(path)
            && file().is_err_and(|e| matches!(e.kind(), NotFound | NotADirectory))
    };
    paths.filter(is_gone).cloned().collect()
}

/// Create the directories that lead to a file in the copy in `dir`, and return its
/// path. Fails with [`io::ErrorKind::AlreadyExists`] if something else is there.
pub fn create_parents(dir: &Path, listed: &Listed) -> io::Result<PathBuf> {
    let mut path = dir.to_path_buf();
    let mut names = listed.path.split('/').peekable();
    while let Some(name) = names.next() {
        path.push(name);
        if names.peek().is_none() {
            break;
        }
        match fs::create_dir(&path) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                if !fs::symlink_metadata(&path)?.is_dir() {
                    return Err(e);
                }
            }
            result => result?,
        }
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    /// Create a file that was written some time ago
    pub(super) fn put(dir: &Path, path: &str, contents: &[u8]) {
        let path = dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, contents).unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - 2 * SETTLE).unwrap();
    }

    pub(super) fn scan_all(dir: &Path, known: &Files) -> Scan {
        scan(dir, known, || true).unwrap()
    }

    fn paths(files: &Files) -> Vec<&str> {
        files.keys().map(String::as_str).collect()
    }

    fn listed(path: &str, contents: &[u8]) -> Listed {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "file", contents);
        let files = scan_all(dir.path(), &Files::new()).files;
        let source = &files["file"];
        Listed {
            path: path.into(),
            file: source.1.id(),
            size: source.1.size(),
        }
    }

    #[test]
    fn a_scan_finds_what_can_be_shared() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        put(dir, "b.txt", b"b");
        put(dir, "sub/a.txt", b"a");
        put(dir, ".env", b"secret");
        put(dir, "sub/.ssh/key", b"secret");
        let first = scan_all(dir, &Files::new());
        assert_eq!(paths(&first.files), ["b.txt", "sub/a.txt"]);
        assert!(first.changed);

        // Nothing is read again
        let second = scan_all(dir, &first.files);
        assert!(!second.changed);
        let is_same = |(path, source)| Arc::ptr_eq(source, &first.files[path]);
        assert!(second.files.iter().all(is_same));

        // Whoever writes to this may not be done
        fs::write(dir.join("new.txt"), b"new").unwrap();
        assert!(!scan_all(dir, &first.files).changed);
        put(dir, "new.txt", b"new");
        put(dir, "b.txt", b"changed");
        fs::remove_file(dir.join("sub/a.txt")).unwrap();
        let third = scan_all(dir, &first.files);
        assert!(third.changed);
        assert_eq!(paths(&third.files), ["b.txt", "new.txt"]);
        fs::remove_file(dir.join("b.txt")).unwrap();
        assert!(scan_all(dir, &third.files).changed);

        // An error is something else than an empty folder
        assert!(scan(&dir.join("missing"), &third.files, || true).is_err());
        assert!(scan(dir, &Files::new(), || false).is_err());
        // So is a folder whose drive is gone
        let empty = tempfile::tempdir().unwrap();
        assert!(!scan_all(empty.path(), &Files::new()).changed);
        assert!(scan(empty.path(), &third.files, || true).is_err());
        fs::write(empty.path().join("new.txt"), b"new").unwrap();
        assert!(scan_all(empty.path(), &third.files).changed);
    }

    /// Store and read something, as a restart does
    fn restarted<T: Serialize + for<'a> Deserialize<'a>>(value: &T) -> T {
        postcard::from_bytes(&postcard::to_allocvec(value).unwrap()).unwrap()
    }

    #[test]
    fn a_file_that_only_looks_the_same_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let (old, new) = (listed("a.txt", b"old"), listed("a.txt", b"new"));
        let compare = |listed: &_, known: &_| compare(dir, listed, Some(known), None, || true);
        put(dir, "a.txt", b"old");
        let source = SourceFile::new(dir.join("a.txt")).unwrap();
        let known = Copied::new(source, old.file);
        for known in [&known, &restarted(&known)] {
            let is_outdated = matches!(compare(&new, known).unwrap(), Comparison::Outdated(_));
            assert!(is_outdated);
        }

        let modified = fs::metadata(dir.join("a.txt")).unwrap().modified().unwrap();
        fs::write(dir.join("a.txt"), b"OLD").unwrap();
        let file = fs::File::options().write(true).open(dir.join("a.txt"));
        file.unwrap().set_modified(modified).unwrap();
        assert!(known.source.is_unchanged());
        for known in [&known, &restarted(&known)] {
            assert!(matches!(compare(&new, known), Ok(Comparison::Kept(_))));
        }
    }

    #[test]
    #[cfg(unix)]
    fn a_shared_file_is_known_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        put(dir, "a.txt", b"old");
        let first = scan_all(dir, &Files::new());
        let stored = restarted(&first.files["a.txt"].0);
        let hashes = first.files["a.txt"].1.clone();
        let known = Files::from([("a.txt".into(), Arc::new((stored, hashes)))]);
        let again = scan_all(dir, &known);
        assert!(!again.changed);

        // Both exist for a moment, so they are different files
        put(dir, "b.txt", b"OLD");
        let modified = fs::metadata(dir.join("a.txt")).unwrap().modified().unwrap();
        let file = fs::File::options().write(true).open(dir.join("b.txt"));
        file.unwrap().set_modified(modified).unwrap();
        fs::rename(dir.join("b.txt"), dir.join("a.txt")).unwrap();
        assert!(scan_all(dir, &again.files).changed);
    }

    #[test]
    fn only_what_is_gone_is_forgotten() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "sub/there", b"");
        let paths = ["sub/there", "sub/gone", "gone/a", "sub/there/a", "listed"];
        let paths = paths.map(String::from);
        let gone = find_gone(dir.path(), &[listed("listed", b"")], paths.iter());
        assert_eq!(gone, ["sub/gone", "gone/a", "sub/there/a"]);
    }

    #[test]
    fn a_file_that_was_put_there_without_a_note_can_be_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let [first, second, third] =
            [&b"1"[..], b"second", b"3"].map(|contents| listed("a.txt", contents));
        put(dir, "a.txt", b"1");
        let source = SourceFile::new(dir.join("a.txt")).unwrap();
        let known = restarted(&Copied::new(source, first.file));

        put(dir, "a.txt", b"second");
        let compare = |coming| compare(dir, &third, Some(&known), coming, || true).unwrap();
        assert!(matches!(compare(None), Comparison::Kept(_)));
        let Comparison::Outdated(found) = compare(Some(&second)) else {
            panic!("we have put it there");
        };
        assert_eq!(found.file, second.file);
        put(dir, "a.txt", b"SECOND");
        assert!(matches!(compare(Some(&second)), Comparison::Kept(_)));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn unusable_names_are_counted() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        for name in [&b"a\xff"[..], b"a\nb", b"a\\b"] {
            fs::write(dir.path().join(std::ffi::OsStr::from_bytes(name)), b"").unwrap();
        }
        let scan = scan_all(dir.path(), &Files::new());
        assert_eq!((scan.files.len(), scan.skipped), (0, 3));
    }

    #[test]
    fn a_list_cannot_lead_out_of_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        put(dir.path(), "sub/a.txt", b"a");
        let files = scan_all(dir.path(), &Files::new()).files;
        let listing = write_listing(&files).unwrap();
        let (read, unusable) = read_listing(&listing).unwrap();
        assert_eq!((&read[..], unusable), (&[listed("sub/a.txt", b"a")][..], 0));

        let long = "x/".repeat(MAX_PATH_SIZE / 2) + "x";
        let wrong = [
            "",
            "/",
            "/a",
            "a/",
            "a//b",
            "../a",
            "a/../../b",
            "a/./b",
            "a\\b",
            ".hidden",
            "a/.git/hooks/b",
            "a\nb",
            &long,
        ];
        let mut list: Vec<_> = wrong.iter().map(|path| listed(path, b"a")).collect();
        list.push(listed("fine", b"a"));
        // Only once
        list.push(listed("fine", b"b"));
        let mut large = listed("large", b"a");
        large.size = MAX_FILE_SIZE + 1;
        list.push(large);
        let listing = postcard::to_allocvec(&list).unwrap();
        let (read, unusable) = read_listing(&listing).unwrap();
        assert_eq!(read, [listed("fine", b"a")]);
        assert_eq!(unusable, wrong.len() + 2);
        assert!(read_listing(&listing[..listing.len() - 1]).is_none());
        // Claims to have more files than there can be
        assert!(read_listing(&[0xff, 0xff, 0xff, 0xff, 0x0f]).is_none());
    }

    #[test]
    fn only_our_own_versions_are_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let (old, new) = (listed("sub/a.txt", b"old"), listed("sub/a.txt", b"new"));
        let compare = |listed: &Listed, known: Option<&Copied>| {
            compare(dir, listed, known, None, || true).unwrap()
        };
        assert!(matches!(compare(&old, None), Comparison::Missing));

        put(dir, "sub/a.txt", b"old");
        let Comparison::Same(known) = compare(&old, None) else {
            panic!("it has the same contents");
        };
        assert!(matches!(
            compare(&new, Some(&known)),
            Comparison::Outdated(_)
        ));
        // It was never shared
        let Comparison::Kept(Some(other)) = compare(&new, None) else {
            panic!("it is something else");
        };
        assert!(matches!(compare(&new, Some(&other)), Comparison::Kept(_)));
        // Unless it is by now
        assert!(matches!(compare(&old, Some(&other)), Comparison::Same(_)));

        // Another date does not matter, but other contents do
        let path = dir.join("sub/a.txt");
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now()).unwrap();
        assert!(matches!(
            compare(&new, Some(&known)),
            Comparison::Outdated(_)
        ));
        for contents in [&b"OLD"[..], b"longer"] {
            put(dir, "sub/a.txt", contents);
            assert!(matches!(compare(&new, Some(&known)), Comparison::Kept(_)));
        }

        // Something else is in the way
        put(dir, "file", b"");
        assert!(matches!(
            compare(&listed("sub", b"a"), None),
            Comparison::Kept(None)
        ));
        let below = listed("file/a", b"a");
        assert!(matches!(compare(&below, None), Comparison::Kept(None)));
        assert!(create_parents(dir, &below).is_err());
        #[cfg(unix)]
        {
            let elsewhere = tempfile::tempdir().unwrap();
            std::os::unix::fs::symlink(elsewhere.path(), dir.join("link")).unwrap();
            let beyond = listed("link/a", b"a");
            assert!(matches!(compare(&beyond, None), Comparison::Kept(None)));
            assert!(create_parents(dir, &beyond).is_err());
        }
        let path = create_parents(dir, &listed("x/y/z", b"a")).unwrap();
        assert!(path.parent().unwrap().is_dir() && !path.exists());
    }
}
