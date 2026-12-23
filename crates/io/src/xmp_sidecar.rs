//! A raw file's XMP sidecar on disk: finding the one there is, and rewriting it in place.
//!
//! [`update`] writes into the existing file, so its identity and creation time stay as they were.
//! Because that isn't atomic, the old and new bytes and the file's identity are first stored, with
//! a checksum, in a private backup folder. One claim per sidecar in that folder is held from there
//! until the outcome is recorded and the backup is gone.
//!
//! [`recover`] acts on a backup left behind only when the file holds one of its two versions: a
//! verified or complete write is finished off, and beside an untouched file the unsaved version is
//! kept in the folder. Anything else is a conflict, a partly written file included, as it can't be
//! told from another program's work: the file and the backup stay as they are, plain copies of both
//! versions are put beside the backup, and nothing is written until the user moves it away.
//! The file is never restored automatically.
//!
//! Limits: the lock is advisory outside Windows, and the claim only binds users of the same backup
//! folder; a file is identified by its volume (Windows) or device (Unix), its file index or inode
//! and its creation time, and can't be updated elsewhere. Other programs can read a partly written
//! file while a write runs.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::camera_raw_xmp::MAX_XMP_BYTES;

/// Starts a backup record; the digit is its version.
const MAGIC: &[u8] = b"PCXMPBAK2";
/// The record's phase: a write that may be unfinished, or one that was verified.
const PENDING: u8 = 1;
const COMMITTED: u8 = 2;

/// The sidecar there is beside `raw`: `IMG.xmp` (as Camera Raw names it), else `IMG.CR2.xmp`, in
/// any letter case. `None` when there is none; an error when that can't be told.
pub fn find(raw: &str) -> io::Result<Option<String>> {
    let (dir, names) = names(raw);
    let exact = format!("{dir}{}", names[0]);
    match fs::symlink_metadata(&exact) {
        Ok(_) => return Ok(Some(exact)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let entries = match fs::read_dir(if dir.is_empty() { "." } else { dir }) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    // The best match: `IMG.xmp` before `IMG.CR2.xmp`, the exact case before another.
    let mut best: Option<(usize, bool, String)> = None;
    for entry in entries {
        let name = entry?.file_name();
        let Some(name) = name.to_str() else { continue };
        for (rank, wanted) in names.iter().enumerate() {
            if name.eq_ignore_ascii_case(wanted) {
                let found = (rank, name != wanted, name.to_string());
                if best.as_ref().is_none_or(|best| found < *best) {
                    best = Some(found);
                }
            }
        }
    }
    Ok(best.map(|(_, _, name)| format!("{dir}{name}")))
}

/// The folder of `raw`, and the two names its sidecar can have, the usual one first.
fn names(raw: &str) -> (&str, [String; 2]) {
    let cut = raw.rfind(std::path::is_separator).map_or(0, |at| at + 1);
    let (dir, file) = raw.split_at(cut);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    (dir, [format!("{stem}.xmp"), format!("{file}.xmp")])
}

/// What an error of [`update`] says about the sidecar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteState {
    /// Nothing was written, or the file is no longer the one that was opened.
    Untouched,
    /// A write was started on the opened file and could not be verified.
    Unknown,
    /// The new bytes were written to the opened file, synced and read back; what failed came after.
    Verified,
}

/// An error raised once writing had started.
#[derive(Debug)]
struct AfterWrite {
    state: WriteState,
    message: String,
}

impl std::fmt::Display for AfterWrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for AfterWrite {}

fn after_write(state: WriteState, kind: io::ErrorKind, message: String) -> io::Error {
    io::Error::new(kind, AfterWrite { state, message })
}

/// The [`WriteState`] of an error returned by [`update`].
pub fn write_state(error: &io::Error) -> WriteState {
    error.get_ref().and_then(|inner| inner.downcast_ref::<AfterWrite>()).map_or(WriteState::Untouched, |after| after.state)
}

/// Writes `new` into the sidecar, which must still hold `expected`. Refuses a link, a read-only,
/// locked or changed file, one another save is working on, and one with an unresolved earlier
/// write. `Ok` only when the outcome is recorded and the backup is gone.
pub fn update(sidecar: &Path, expected: &[u8], new: &[u8], backups: &Path) -> io::Result<()> {
    update_at(sidecar, expected, new, backups, |_, _| Ok(()))
}

/// Where [`update_at`] has got to.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// The new bytes are written; which file has the sidecar's name is not looked up yet.
    Identify,
    /// The file has been read back, into the buffer `reached` is given; it is not compared yet.
    ReadBack,
    /// The new bytes are verified; the outcome is not recorded yet.
    Written,
    /// The outcome is recorded; the backup is still there.
    Recorded,
}

/// [`update`], telling `reached` how far it is: tests stop it there, or change what was read back.
fn update_at(sidecar: &Path, expected: &[u8], new: &[u8], backups: &Path, mut reached: impl FnMut(Step, &mut Vec<u8>) -> io::Result<()>) -> io::Result<()> {
    if new.len() > MAX_XMP_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "the sidecar would be too large"));
    }
    let destination = Destination::new(sidecar, backups);
    create_private(backups)?;
    // Declared first, so released last.
    let _claim = destination.claim()?;
    let mut file = open_locked(sidecar)?;
    reconcile(&mut file, &destination)?;
    if read(&mut file)? != expected {
        return Err(changed());
    }
    let id = identity(&file)?;
    let record = destination.pending(id, expected, new);
    photocraft_format::atomic_write(&destination.backup, &record)?;
    // Nothing is written over before the copy of it has been read back.
    if read_record(&destination.backup)?.as_ref() != Some(&record) {
        return Err(io::Error::other("the backup did not read back as written"));
    }
    // A failed write is not undone: what is there stays, and the backup holds both versions.
    rewrite(&mut file, new).map_err(|error| {
        let message = format!("the sidecar may be partly written: {error}. Both versions are in {}", destination.backup.display());
        after_write(WriteState::Unknown, error.kind(), message)
    })?;
    // A program may have put another file there, or ignored the lock, meanwhile. A lookup or a read that fails, or the
    // same file not holding what was written, leaves the write unverified, which is not the same as not made: the
    // backup stays.
    let unverified = |kind: io::ErrorKind, why: String| {
        let message = format!("the sidecar was written, but {why}. Both versions are in {}", destination.backup.display());
        after_write(WriteState::Unknown, kind, message)
    };
    let found = reached(Step::Identify, &mut Vec::new())
        .and_then(|()| identity_at(sidecar))
        .map_err(|error| unverified(error.kind(), format!("the file could not be identified afterwards: {error}")))?;
    if found != id {
        return Err(changed());
    }
    let mut back = Vec::new();
    read(&mut file)
        .and_then(|bytes| {
            back = bytes;
            reached(Step::ReadBack, &mut back)
        })
        .map_err(|error| unverified(error.kind(), format!("it could not be read back: {error}")))?;
    if back != new {
        return Err(unverified(io::ErrorKind::Other, "it does not read back as written".to_string()));
    }
    // The outcome is recorded before the copy goes, so a finished write is never undone.
    let unrecorded =
        |error: io::Error| after_write(WriteState::Verified, error.kind(), format!("the sidecar was written, but that could not be recorded: {error}"));
    reached(Step::Written, &mut Vec::new()).map_err(unrecorded)?;
    if read_record(&destination.backup).map_err(unrecorded)?.as_ref() != Some(&record) {
        return Err(unrecorded(io::Error::other("its backup is no longer the one this save made")));
    }
    photocraft_format::atomic_write(&destination.backup, &destination.committed()).map_err(unrecorded)?;
    reached(Step::Recorded, &mut Vec::new())
        .and_then(|()| fs::remove_file(&destination.backup))
        .map_err(|error| after_write(WriteState::Verified, error.kind(), format!("the sidecar was written, but its backup could not be removed: {error}")))
}

/// Settles a write [`update`] didn't finish, without writing to the sidecar. An error when it can't
/// be told what happened, which keeps the file and the backup as they are.
pub fn recover(sidecar: &Path, backups: &Path) -> io::Result<()> {
    let destination = Destination::new(sidecar, backups);
    if !destination.backup.try_exists()? {
        return Ok(());
    }
    // Everything is decided under the claim, so a write that is still running keeps its backup.
    let _claim = destination.claim()?;
    match open_locked(sidecar) {
        Ok(mut file) => reconcile(&mut file, &destination),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let Some(record) = read_record(&destination.backup)? else { return Ok(()) };
            match destination.decode(&record) {
                Some(Record::Committed) => fs::remove_file(&destination.backup)?,
                Some(Record::Pending { original, intended, .. }) => {
                    return Err(destination.conflict("the sidecar is gone", &record, Some((original, intended))));
                }
                None => return Err(destination.conflict(DAMAGED, &record, None)),
            }
            Ok(())
        }
        Err(error) => Err(error),
    }
}

/// [`recover`] for whichever sidecar `raw` has, or had under its usual names.
pub fn recover_raw(raw: &str, backups: &Path) -> io::Result<()> {
    // Usually no write is pending at all: the filmstrip asks often, so look no further then.
    let none = match fs::read_dir(backups) {
        Ok(mut entries) => !entries.any(|entry| entry.map_or(true, |entry| entry.path().extension().is_some_and(|x| x == "xmpbak"))),
        Err(error) => error.kind() == io::ErrorKind::NotFound,
    };
    if none {
        return Ok(());
    }
    let (dir, names) = names(raw);
    // A folder that can't be listed still has its usual names checked.
    let found = find(raw).ok().flatten();
    for path in found.into_iter().chain(names.map(|name| format!("{dir}{name}"))) {
        recover(Path::new(&path), backups)?;
    }
    Ok(())
}

/// Whether [`update`] left a record for a sidecar of `raw` (the one it has, or its usual names) that nothing has
/// settled yet. Changes nothing.
pub fn pending_raw(raw: &str, backups: &Path) -> io::Result<bool> {
    let (dir, names) = names(raw);
    for path in find(raw)?.into_iter().chain(names.map(|name| format!("{dir}{name}"))) {
        if Destination::new(Path::new(&path), backups).backup.try_exists()? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Settles the pending write recorded for the locked sidecar, if any. The caller holds the claim.
fn reconcile(file: &mut File, destination: &Destination) -> io::Result<()> {
    let backup = &destination.backup;
    let Some(record) = read_record(backup)? else { return Ok(()) };
    // The whole record is checked before anything is done on its word.
    let (id, original, intended) = match destination.decode(&record) {
        Some(Record::Committed) => {
            fs::remove_file(backup)?;
            return Ok(());
        }
        Some(Record::Pending { id, original, intended }) => (id, original, intended),
        None => return Err(destination.conflict(DAMAGED, &record, None)),
    };
    let both = Some((original, intended));
    // Before the content: a file put there with the same bytes is not the one that was written.
    if identity(file)? != id {
        return Err(destination.conflict("another file has taken the sidecar's place", &record, both));
    }
    let current = read(file)?;
    if current == intended {
        file.sync_all()?;
        photocraft_format::atomic_write(backup, &destination.committed())?;
        fs::remove_file(backup)?;
        return Ok(());
    }
    // Neither version: partly written, or another program's. Nothing tells which.
    if current != original {
        return Err(destination.conflict("the sidecar holds neither the earlier nor the new version", &record, both));
    }
    file.sync_all()?;
    // The unsaved bytes are set aside with the old ones, not thrown away.
    fs::rename(backup, destination.beside(&record, "kept"))?;
    Ok(())
}

fn changed() -> io::Error {
    io::Error::other("the sidecar was changed by another program")
}

/// What tells one file from another put in its place: its volume or device, its number there and
/// its creation time (0 where there is none).
fn identity(file: &File) -> io::Result<[u64; 3]> {
    #[cfg(windows)]
    {
        let information = winapi_util::file::information(file)?;
        Ok([information.volume_serial_number(), information.file_index(), created(&file.metadata()?)])
    }
    #[cfg(unix)]
    {
        Ok(identity_of(&file.metadata()?))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Err(io::Error::new(io::ErrorKind::Unsupported, "files can't be told apart on this system"))
    }
}

#[cfg(unix)]
fn identity_of(metadata: &fs::Metadata) -> [u64; 3] {
    use std::os::unix::fs::MetadataExt;
    [metadata.dev(), metadata.ino(), created(metadata)]
}

fn created(metadata: &fs::Metadata) -> u64 {
    let created = metadata.created().ok().and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok());
    created.map_or(0, |at| u64::try_from(at.as_nanos()).unwrap_or(u64::MAX))
}

/// [`identity`] of the regular file that has this name now; a link is not followed.
fn identity_at(path: &Path) -> io::Result<[u64; 3]> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file (links are not written through)"));
    }
    // Not by opening it on Unix: on some network file systems closing that would drop the lock.
    #[cfg(unix)]
    {
        Ok(identity_of(&metadata))
    }
    #[cfg(not(unix))]
    {
        identity(&File::open(path)?)
    }
}

/// How many names (hard links) the file has.
fn names_of(file: &File) -> io::Result<u64> {
    #[cfg(unix)]
    {
        Ok(std::os::unix::fs::MetadataExt::nlink(&file.metadata()?))
    }
    #[cfg(windows)]
    {
        Ok(winapi_util::file::information(file)?.number_of_links())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        Ok(1)
    }
}

/// The existing regular, writable file, opened without truncating it and locked until dropped.
fn open_locked(path: &Path) -> io::Result<File> {
    let before = identity_at(path)?;
    // Checked here too: a privileged user can open a read-only file for writing.
    if fs::symlink_metadata(path)?.permissions().readonly() {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the file is read-only"));
    }
    let file = OpenOptions::new().read(true).write(true).open(path)?;
    locked(file.try_lock())?;
    if !file.metadata()?.is_file() || identity(&file)? != before {
        return Err(changed());
    }
    if names_of(&file)? > 1 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the file has more than one name (a hard link)"));
    }
    Ok(file)
}

/// Without a lock nothing is written, also where the file system has none.
fn locked(result: Result<(), TryLockError>) -> io::Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(io::ErrorKind::WouldBlock, "the file is locked by another program")),
        Err(TryLockError::Error(error)) => Err(io::Error::new(error.kind(), format!("the file can't be locked: {error}"))),
    }
}

fn read(file: &mut File) -> io::Result<Vec<u8>> {
    file.seek(SeekFrom::Start(0))?;
    let mut bytes = Vec::new();
    file.take(MAX_XMP_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Empties the file, writes `bytes` into it, syncs and reads back. Emptied first, so that a cut-off
/// write leaves only a start of `bytes`, never a mix with what was there.
fn rewrite(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    if read(file)? != bytes {
        return Err(io::Error::other("the sidecar did not read back as written"));
    }
    Ok(())
}

fn create_private(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

const DAMAGED: &str = "its backup is damaged";

/// One sidecar's files in the backup folder.
struct Destination {
    /// Hash of the sidecar's full path, its name in any letter case, whether or not it is there.
    key: blake3::Hash,
    backup: PathBuf,
    claim: PathBuf,
}

/// What a backup holds.
enum Record<'a> {
    /// A write that may be unfinished.
    Pending { id: [u64; 3], original: &'a [u8], intended: &'a [u8] },
    /// One that was verified.
    Committed,
}

impl Destination {
    fn new(sidecar: &Path, backups: &Path) -> Self {
        let parent = sidecar.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        let name = sidecar.file_name().unwrap_or_default().as_encoded_bytes().to_ascii_lowercase();
        let key = blake3::hash(&[parent.as_os_str().as_encoded_bytes(), b"/", &name].concat());
        let hex = key.to_hex();
        Self { key, backup: backups.join(format!("{hex}.xmpbak")), claim: backups.join(format!("{hex}.claim")) }
    }

    /// Held until dropped; who holds it alone touches the backup. The file stays: removing it
    /// would let two writers each lock their own.
    fn claim(&self) -> io::Result<File> {
        let file = OpenOptions::new().write(true).create(true).truncate(false).open(&self.claim)?;
        locked(file.try_lock())?;
        Ok(file)
    }

    /// A record: the magic, the phase, the destination, the body and a checksum of all of it.
    fn record(&self, phase: u8, body: &[u8]) -> Vec<u8> {
        let mut record = [MAGIC, &[phase], self.key.as_bytes(), body].concat();
        let sum = blake3::hash(&record);
        record.extend_from_slice(sum.as_bytes());
        record
    }

    fn pending(&self, id: [u64; 3], original: &[u8], intended: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();
        for number in id {
            body.extend_from_slice(&number.to_le_bytes());
        }
        for part in [original, intended] {
            body.extend_from_slice(&(part.len() as u64).to_le_bytes());
            body.extend_from_slice(part);
        }
        self.record(PENDING, &body)
    }

    fn committed(&self) -> Vec<u8> {
        self.record(COMMITTED, &[])
    }

    /// `None` for a record that isn't whole, or is another sidecar's.
    fn decode<'a>(&self, record: &'a [u8]) -> Option<Record<'a>> {
        fn number(body: &mut &[u8]) -> Option<u64> {
            let whole = *body;
            let (bytes, rest) = whole.split_at_checked(8)?;
            *body = rest;
            Some(u64::from_le_bytes(bytes.try_into().ok()?))
        }
        let (content, sum) = record.split_at_checked(record.len().checked_sub(32)?)?;
        if blake3::hash(content).as_bytes() != sum {
            return None;
        }
        let (phase, rest) = content.strip_prefix(MAGIC)?.split_first()?;
        let mut body = rest.strip_prefix(&self.key.as_bytes()[..])?;
        match *phase {
            COMMITTED => body.is_empty().then_some(Record::Committed),
            PENDING => {
                let id = [number(&mut body)?, number(&mut body)?, number(&mut body)?];
                let mut parts: [&[u8]; 2] = [&[]; 2];
                for part in &mut parts {
                    let length = usize::try_from(number(&mut body)?).ok()?;
                    (*part, body) = body.split_at_checked(length)?;
                }
                let [original, intended] = parts;
                body.is_empty().then_some(Record::Pending { id, original, intended })
            }
            _ => None,
        }
    }

    /// A name beside the backup that only this record gets.
    fn beside(&self, record: &[u8], suffix: &str) -> PathBuf {
        let sum = blake3::hash(record).to_hex();
        self.backup.with_extension(format!("{}.{suffix}", sum.get(..16).unwrap_or_default()))
    }

    /// The error for a write that can't be settled, with plain copies of both versions made for the
    /// user to choose from.
    fn conflict(&self, why: &str, record: &[u8], both: Option<(&[u8], &[u8])>) -> io::Error {
        let mut copies = String::new();
        if let Some((original, intended)) = both {
            let [old, new] = ["original.xmp", "unsaved.xmp"].map(|suffix| self.beside(record, suffix));
            if photocraft_format::atomic_write(&old, original).and_then(|()| photocraft_format::atomic_write(&new, intended)).is_ok() {
                copies = format!(" The earlier version is {} and the unsaved one is {}.", old.display(), new.display());
            }
        }
        io::Error::other(format!(
            "an earlier save was interrupted and {why}; nothing was written.{copies} Keep what you need, then move {} elsewhere to edit the sidecar as it is now",
            self.backup.display()
        ))
    }
}

/// `None` when there is no record.
fn read_record(backup: &Path) -> io::Result<Option<Vec<u8>>> {
    match photocraft_format::read_file_limited(backup, 2 * (MAX_XMP_BYTES as u64 + 8) + 128) {
        Ok(record) => Ok(Some(record)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "xmp_sidecar_tests.rs"]
mod tests;
