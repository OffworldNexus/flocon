//! The filesystem, independent of how it is served.
//!
//! # Concurrency and durability
//!
//! Changes all go through one connection, the writer, inside a transaction that
//! stays open for up to [`COMMIT_INTERVAL`]. Hundreds of operations then share
//! the cost of one commit. A crash loses at most the open transaction, which is
//! what a filesystem owes to those who did not call `fsync`, and an operation is
//! never applied by half.
//!
//! `fsync` commits, then flushes the write-ahead log to the disk through its own
//! file descriptor and without holding the writer. Concurrent calls share one
//! flush.
//!
//! Readers have their own connections and only see what is committed. The inodes
//! changed by the open transaction are therefore listed in [`Dirty`], and reads
//! that involve one of them use the writer's connection instead.

mod acl;
mod blocks;
pub mod check;
mod data;
mod dir;
mod error;
mod inode;
mod schema;
mod usage;
mod vfs;
mod xattr;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::ops::Deref;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rusqlite::Connection;
use rusqlite::config::DbConfig;
use tracing::{debug, error, info};

pub use data::Seek;
pub use dir::{DirItem, New, RenameMode};
use error::cannot_open;
pub use error::{Error, Result, refuse};
pub use inode::{Changes, Inode, now};
pub use schema::create;
pub use xattr::SetMode;

use dir::Entry;

/// Inode number.
pub type Ino = u64;

pub const ROOT: Ino = 1;
/// The largest block of a file: a write above it is cut into blocks of this size, and
/// a block is never longer. As in the engine before the rewrite (`block_size`).
pub const BLOCK_SIZE: usize = 1 << 20;
/// The largest size of a file: 128 TiB, as it was when files were cut in pieces of
/// 64 KiB. It is a limit of its own, which the number of a file does not share.
pub const MAX_SIZE: u64 = 1 << 47;

/// A name, bound as the `text` the model declares. The bytes go to SQLite as they
/// are: SQLite does not check text that is bound this way, so a name need not be
/// UTF-8. Bound as a slice, it would be a `blob`, which the model does not have.
#[derive(Clone, Copy)]
struct Name<'a>(&'a [u8]);

impl rusqlite::ToSql for Name<'_> {
    fn to_sql(&self, a: rusqlite::types::Assign) -> rusqlite::Result<()> {
        // SAFETY: the destructor is SQLITE_TRANSIENT, so SQLite copies the bytes
        // before the call returns, and `self.0` is alive for the whole call.
        unsafe { a.assign_text_slice(self.0, rusqlite::ffi::SQLITE_TRANSIENT()) }
    }
}

/// How long a change may wait before it is committed.
const COMMIT_INTERVAL: Duration = Duration::from_secs(1);
/// How much data one transaction may carry.
const COMMIT_BYTES: u64 = 12 << 20;
/// Size of the write-ahead log, in pages, from which it is copied back to the
/// main file in the background.
const WAL_SOFT: i32 = 16 << 10;
/// Size from which writers wait for that copy, so that the log stops growing.
const WAL_HARD: i32 = 64 << 10;
/// Space left on the host's disk for the log and for deletions to go through.
const RESERVE: i64 = 64 << 20;
/// Room kept for the rows and pages that a write adds beyond its data.
const SLACK: i64 = 64 << 10;
/// Copies of the log that `close` tries before it fails. Each one waits for the
/// readers up to the busy timeout, so a stop is bounded by this many of them.
const CLOSE_COPIES: usize = 2;

/// Resources the store may use.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Memory for database pages, all connections together.
    pub cache_mib: usize,
    /// Reads that can run at the same time.
    pub readers: usize,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            cache_mib: 48,
            readers: 4,
        }
    }
}

/// A change in progress.
struct Tx<'a> {
    conn: &'a Connection,
    touched: RefCell<Vec<Ino>>,
    store: &'a Store,
    /// The subdirectory changes of the open transaction, see `Dirty::subdirs`.
    subdirs: &'a RefCell<HashMap<Ino, i64>>,
}

impl Tx<'_> {
    /// Marks an inode as changed: until the commit, it is read through the writer.
    fn touch(&self, ino: Ino) {
        self.touched.borrow_mut().push(ino);
    }

    /// A directory got (`delta` > 0) or lost (`delta` < 0) a subdirectory. It is
    /// counted at the commit, with the others of this transaction.
    fn subdir(&self, dir: Ino, delta: i64) {
        if delta != 0 {
            *self.subdirs.borrow_mut().entry(dir).or_default() += delta;
        }
    }

    /// The subdirectory counts as this transaction sees them.
    fn counts(&self) -> Counts<'_> {
        Counts {
            store: self.store,
            pending: Some(self.subdirs),
            read: Cell::new(false),
            learned: RefCell::default(),
        }
    }
}

/// The only connection that writes, and its open transaction.
struct Writer {
    conn: Connection,
    /// When the open transaction began, if there is one.
    since: Option<Instant>,
    /// Data written by the open transaction.
    bytes: u64,
    /// Changes to the subdirectory counts made by the open transaction.
    subdirs: RefCell<HashMap<Ino, i64>>,
}

/// What readers cannot see yet.
#[derive(Default)]
struct Dirty {
    inodes: HashSet<Ino>,
    /// Number of transactions committed since the store was opened.
    commits: u64,
    /// The subdirectories of each directory that has any, as committed. The
    /// model keeps no count: a directory's link count is 2 plus these, and counting
    /// them from the links costs one probe per entry on every lookup of the
    /// directory. Only the writer changes them, and it does so at the commit, under
    /// this lock, so that a reader checking `commits` sees a count of the state its
    /// query read. Opening the store counts them from the image.
    subdirs: HashMap<Ino, u32>,
    /// The names of directories in the order of a listing, for those that have been
    /// listed and not changed since, see `dir::entries`. A listing is resumed chunk by
    /// chunk, and each chunk would otherwise sort the whole directory. A commit
    /// forgets the directories it changed, which are the inodes it touched. The
    /// budget is `LISTED_MAX`, see `listing_weight`.
    listings: HashMap<Ino, Arc<Vec<Entry>>>,
    /// What `listings` holds of the budget `LISTED_MAX`.
    listed: usize,
}

/// The budget of the names of directories that are remembered, see
/// `Dirty::listings`. Estimated at about 20 MiB when full: an entry of a listing
/// is about 40 bytes, and its name is a heap allocation of its own. `listing_weight`
/// charges empty listings too.
const LISTED_MAX: usize = 1 << 18;

impl Dirty {
    /// Remembers a value that a read computed from the committed state, within the
    /// limits. The caller has checked that no commit came in since the read.
    fn remember(&mut self, learned: Learned) {
        match learned {
            Learned::Listing(dir, list) => {
                let weight = listing_weight(&list);
                if !self.listings.contains_key(&dir) && self.listed + weight <= LISTED_MAX {
                    self.listed += weight;
                    self.listings.insert(dir, list);
                }
            }
        }
    }
}

/// What a remembered listing costs of `LISTED_MAX`: its names, and one for the
/// listing itself. Without the one, a directory with no names would cost nothing,
/// and the map of listings would grow with every directory that is read.
fn listing_weight(list: &[Entry]) -> usize {
    1 + list.len()
}

/// A value that a read computed from its snapshot, to remember if no commit came in
/// between: see `view_with`.
enum Learned {
    Listing(Ino, Arc<Vec<Entry>>),
}

/// The derived values of a read: the subdirectory counts of directories, and the
/// listings of directories. A reader takes them from the committed state; the writer
/// sees its open transaction too.
struct Counts<'a> {
    store: &'a Store,
    /// The open transaction, when the read goes through the writer.
    pending: Option<&'a RefCell<HashMap<Ino, i64>>>,
    /// Whether a value was taken from the committed state. Such a read is only good
    /// if no commit came in between.
    read: Cell<bool>,
    /// What the read computed, to remember once it is known to be good.
    learned: RefCell<Vec<Learned>>,
}

impl Counts<'_> {
    fn subdirs(&self, dir: Ino) -> u32 {
        self.read.set(true);
        let committed = lock(&self.store.dirty)
            .subdirs
            .get(&dir)
            .copied()
            .unwrap_or(0);
        let open = self
            .pending
            .map_or(0, |p| p.borrow().get(&dir).copied().unwrap_or(0));
        // Never negative: a count only changes by the links it has.
        (i64::from(committed) + open) as u32
    }

    /// The names of `dir` in the order of a listing, as `conn` sees them.
    fn listing(&self, conn: &Connection, dir: Ino) -> Result<Arc<Vec<Entry>>> {
        if self.pending.is_some() {
            return Ok(Arc::new(dir::entries(conn, dir)?));
        }
        if let Some(list) = lock(&self.store.dirty).listings.get(&dir) {
            self.read.set(true);
            return Ok(list.clone());
        }
        let list = Arc::new(dir::entries(conn, dir)?);
        self.learned
            .borrow_mut()
            .push(Learned::Listing(dir, list.clone()));
        Ok(list)
    }
}

#[derive(Default)]
struct Signals {
    closing: bool,
    /// There is a transaction to commit in due time.
    open: bool,
    /// Files that nobody uses any more, to erase.
    reap: Vec<Ino>,
    /// The log is worth copying back.
    checkpoint: bool,
    /// Pages may have been freed.
    shrink: bool,
}

/// A filesystem in an image: files, directories and attributes, by inode number.
/// Both front ends share it, from any number of threads.
pub struct Store {
    path: PathBuf,
    writer: Mutex<Writer>,
    readers: Mutex<Vec<Connection>>,
    reader_back: Condvar,
    dirty: Mutex<Dirty>,
    usage: Mutex<usage::Usage>,
    /// Our own descriptor on the write-ahead log, to flush it.
    wal: File,
    /// The last commit known to be on the disk.
    synced: Mutex<u64>,
    wal_pages: Arc<AtomicI32>,
    /// What can still be written before asking the host again for its free space.
    space: AtomicI64,
    /// The rows of the table `inode`, as the writer sees them. Changed under the writer
    /// lock, with each insert and each erasure, so that `statfs` need not count the table.
    files: AtomicI64,
    /// The errno of the error that stopped the store, 0 while it runs. Every
    /// operation then fails with it.
    failed: AtomicI32,
    /// Set by a failure that may leave the log as the only copy of commits: a failed flush of the
    /// log, or a failed sync that SQLite reports, whether or not a second name was made (see
    /// `keep_log`). Then no connection of this store may fold the log into the image or delete it
    /// when it closes: see `Drop for Store`. Nothing clears it; the image stays refused while the
    /// kept name exists.
    retain: AtomicBool,
    /// Set by a failed flush of the log, before `failed`: the log must get its kept name. The
    /// flush makes it as a link at once; where no link can be made, `keep_pending` makes the copy.
    must_keep: AtomicBool,
    signals: Mutex<Signals>,
    wake: Condvar,
    threads: Mutex<Vec<JoinHandle<()>>>,
    /// Holds the lock on the image. SQLite's own locks vanish as soon as any
    /// descriptor on the file is closed by this process, so this field comes
    /// last, to be dropped after all the connections.
    image: Mutex<Option<Locked>>,
}

/// An image opened and locked by this process.
struct Locked(File);

impl Deref for Locked {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

impl Drop for Locked {
    /// Unlocks explicitly: a `flock` belongs to the open file description, and a
    /// duplicate of the descriptor (a process being spawned holds one until it
    /// runs its program) would keep it after the file is closed.
    fn drop(&mut self) {
        // Nothing to do on failure: the lock then ends with the last descriptor.
        unsafe { libc::flock(self.0.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// When the store is dropped after a failure that left its log without a second name, every
/// connection of the store is told not to fold the log into the image or delete it when it
/// closes. SQLite does both when the last connection closes, unless
/// `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE` is set on it. The log may then be the only copy of commits
/// that were answered, so it stays beside the image for recovery. The drop has the store to
/// itself, so no connection is in use here.
impl Drop for Store {
    fn drop(&mut self) {
        if !*self.retain.get_mut() {
            return;
        }
        let writer = self
            .writer
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let readers = self
            .readers
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        for conn in std::iter::once(&writer.conn).chain(readers.iter()) {
            if let Err(e) = conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true) {
                error!(
                    "cannot keep the log {} when the store closes: {e}",
                    self.path.display()
                );
            }
        }
    }
}

/// A panic aborts the release build, and in tests the first one is the news.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Test seam: hooks for the next `fdatasync` of given descriptors, one for each
/// test that arms one; tests run in parallel. A hook runs inside its call, which
/// then fails with `EIO`. The kernel cannot be made to fail a flush on demand;
/// the hook can hold a flush, and the lock it has on `synced`, while a test
/// starts another one.
#[cfg(test)]
type SyncHook = (i32, Box<dyn FnOnce() + Send>);

#[cfg(test)]
static FAIL_NEXT_SYNC: Mutex<Vec<SyncHook>> = Mutex::new(Vec::new());

fn fdatasync(file: &File) -> Result<()> {
    #[cfg(test)]
    {
        let fd = file.as_raw_fd();
        // Taken out before the hook runs: the hook may hold this flush while
        // another one takes the same list.
        let armed = {
            let mut hooks = lock(&FAIL_NEXT_SYNC);
            hooks
                .iter()
                .position(|(f, _)| *f == fd)
                .map(|i| hooks.remove(i))
        };
        if let Some((_, hook)) = armed {
            hook();
            return Err(std::io::Error::from_raw_os_error(libc::EIO).into());
        }
    }
    Ok(file.sync_data()?)
}

#[cfg(test)]
impl Store {
    /// Test seam: the next flush of this store's log fails, with `EIO`, once `hook`
    /// has run inside it.
    pub(crate) fn fail_next_flush(&self, hook: impl FnOnce() + Send + 'static) {
        lock(&FAIL_NEXT_SYNC).push((self.wal.as_raw_fd(), Box::new(hook)));
    }
}

/// Test seam: makes the next background thread named here fail to start, for the
/// image at this path. The system's thread limit cannot be lowered for one test
/// alone, since the other tests run in the same process.
#[cfg(test)]
static FAIL_NEXT_SPAWN: Mutex<Option<(PathBuf, &'static str)>> = Mutex::new(None);

/// Opens an image and locks it. It is free again as soon as the returned guard
/// is dropped, even while a duplicate of the descriptor lives on; or once every
/// thread of a killed process is gone.
fn take(path: &Path, write: bool) -> Result<Locked> {
    // flock needs no write access: a check takes the same lock on a read-only file.
    let image = OpenOptions::new()
        .read(true)
        .write(write)
        .open(path)
        .map_err(|e| cannot_open(path, e))?;
    if unsafe { libc::flock(image.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let e = std::io::Error::last_os_error();
        return Err(if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            Error::Image(format!("{} is already in use", path.display()))
        } else {
            cannot_open(path, e)
        });
    }
    // Wrapped first: a refusal below then unlocks through `Drop`, like any other exit.
    let image = Locked(image);
    // A failed flush of the log, or a failed sync of the image, kept its log under another name,
    // see `Store::keep_log`, or a copy of that log was interrupted. The log then holds commits
    // that a start would append after, and the image may disagree with it, so the image is not
    // opened again until someone has recovered from a copy. Each refusal names the file to
    // recover from.
    let kept = kept_log(path);
    if kept.symlink_metadata().is_ok() {
        return Err(Error::Image(format!(
            "{} is not opened: a failed flush of its log, or a failed sync of the image, kept its log \
             as {}. That file is the log to recover from, together with the image. Do not start \
             Flocon on this image, and do not remove {} or the -wal beside the image. \
             docs/troubleshooting.md says how.",
            path.display(),
            kept.display(),
            kept.display()
        )));
    }
    let partial = partial_log(path);
    if partial.symlink_metadata().is_ok() {
        return Err(Error::Image(format!(
            "{} is not opened: a copy of its log was interrupted, and {} is incomplete. The -wal \
             beside the image, if it exists, is the complete log: recover from it, and do not use \
             {}. docs/troubleshooting.md says how.",
            path.display(),
            partial.display(),
            partial.display()
        )));
    }
    // Each name of the image would keep its own `-wal`. Opened under another name,
    // the changes a crash left in one log are not seen, and can be lost or replayed
    // over newer ones. Read from the descriptor that holds the lock, so nothing else
    // is opened or closed here. The advice is in docs/troubleshooting.md: removing a
    // name can destroy the only log of recent changes, so the message says copy.
    let links = image.metadata().map_err(|e| cannot_open(path, e))?.nlink();
    if links > 1 {
        return Err(Error::Image(format!(
            "{} has {links} hard links. Each name keeps its own -wal file, so opening the image \
             under one name can miss the changes a crash left under another name, and lose them. \
             Do not remove any name. Copy the image and its non-empty -wal file to new names, and \
             check the copies: docs/troubleshooting.md says how.",
            path.display()
        )));
    }
    Ok(image)
}

/// The name a failed sync of the image keeps its log under, beside the image. SQLite
/// never opens a file with this name, so only `take` sees it, and refuses the image.
const KEPT_LOG: &str = "-wal.failed";
/// The name of a copy of the log while it is being made, for a file system without hard
/// links. It becomes `KEPT_LOG` only when it is complete, see `keep_copy`.
const PARTIAL_LOG: &str = "-wal.failed.partial";

/// The name of the log that a failed flush of the log, or a failed sync of the image, kept,
/// beside `path`, the image.
pub(crate) fn kept_log(path: &Path) -> PathBuf {
    beside(path, KEPT_LOG)
}

/// The name of a copy of the log that was interrupted, beside `path`, the image.
pub(crate) fn partial_log(path: &Path) -> PathBuf {
    beside(path, PARTIAL_LOG)
}

fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Test seams: the names armed here are refused the hard link, or interrupted in the
/// middle of their copy, as a file system without hard links, or a full disk, would do.
#[cfg(test)]
static FAIL_NEXT_LINK: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
#[cfg(test)]
static FAIL_NEXT_COPY: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Test seam: the directory sync of the image that is armed here fails, as a disk that
/// loses power before the directory is synced would report.
#[cfg(test)]
static FAIL_NEXT_DIR_SYNC: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
/// Test seam: the sync of the log that a start makes, for the image armed here, fails with `EIO`.
/// Keyed on the path: the descriptor of the log does not exist before the start opens it.
#[cfg(test)]
static FAIL_NEXT_OPEN_SYNC: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Whether `name` is armed in one of the seams above, and disarms it.
#[cfg(test)]
fn armed(seam: &Mutex<Vec<PathBuf>>, name: &Path) -> bool {
    let mut names = lock(seam);
    match names.iter().position(|n| n == name) {
        Some(i) => {
            names.remove(i);
            true
        }
        None => false,
    }
}

/// Makes the kept name as a hard link of the log: the same file, at no cost in room.
fn link_log(log: &Path, kept: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        if armed(&FAIL_NEXT_LINK, kept) {
            return Err(std::io::Error::from_raw_os_error(libc::EPERM));
        }
    }
    std::fs::hard_link(log, kept)
}

/// Whether an error is a failed sync of the image: the copy of the log into it. SQLite
/// counts the pages of a copy as copied once they are written, before a sync makes
/// them durable, and the log is then the only copy of the commits the image lacks
/// (`a_restart_beside_a_reader_after_a_failed_image_sync_is_refused_and_keeps_the_log`).
fn is_image_sync_failure(e: &Error) -> bool {
    matches!(
        e,
        Error::Sqlite(rusqlite::Error::SqliteFailure(f, _))
            if f.extended_code.get() == rusqlite::ffi::SQLITE_IOERR_FSYNC
    )
}

/// Copies the log for a file system without hard links. The copy is written to `partial`,
/// synced, and renamed to `kept` only when it is whole: a name `kept` is always a complete
/// copy. A kill, a power cut or a failure in the middle leaves `partial` behind, and `take`
/// refuses the image while it exists. Nothing is removed on failure, for the same reason.
/// A name that exists is never overwritten.
fn keep_copy(log: &Path, partial: &Path, kept: &Path) -> std::io::Result<()> {
    let mut from = File::open(log)?;
    let mut to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(partial)?;
    #[cfg(test)]
    {
        if armed(&FAIL_NEXT_COPY, kept) {
            // Half of the log, then a failure: what an interruption leaves behind.
            let half = from.metadata()?.len() / 2;
            std::io::copy(&mut std::io::Read::take(&mut from, half), &mut to)?;
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
    }
    std::io::copy(&mut from, &mut to)?;
    to.sync_all()?;
    drop(to);
    if kept.symlink_metadata().is_ok() {
        return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
    }
    std::fs::rename(partial, kept)
}

/// Syncs the directory of a file, so that a name made in it survives a crash.
fn sync_dir_of(path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    {
        if armed(&FAIL_NEXT_DIR_SYNC, path) {
            return Err(std::io::Error::from_raw_os_error(libc::EIO));
        }
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()
}

/// The image as the file it really is. SQLite follows a symbolic link and keeps
/// its `-wal` beside the file the link leads to, so the log this store syncs, and
/// the directory that must be synced for its name, are found from there too. The
/// lock is per file, so it already covers every name of an image.
fn resolve(path: &Path) -> Result<PathBuf> {
    path.canonicalize().map_err(|e| cannot_open(path, e))
}

/// The refusal of an image that is not in WAL mode. `open` and `check` give this same
/// message. The command names the image in single quotes, where a quote of its own is
/// closed, escaped and opened again. A path that is not UTF-8 cannot be written in a
/// message as it is, and a lossy copy of it names another file, which `sqlite3` would
/// create empty: so the command is named without the path, as `upgrade_command` does.
fn not_wal(path: &Path, mode: &str) -> String {
    let fix = match path.to_str() {
        Some(path) => format!(
            "Run `sqlite3 '{}' 'pragma journal_mode = wal'`",
            path.replace('\'', r"'\''")
        ),
        None => "Run `sqlite3` on the image with `pragma journal_mode = wal`".to_string(),
    };
    format!(
        "{} is not in WAL mode (its journal_mode is {mode}). Flocon opens only images in WAL mode: `flocon mkfs` \
         makes them, but a copy made by `vacuum into`, or by any other SQLite tool, may not be. {fix}, then open it \
         again: docs/durability.md says how.",
        path.display()
    )
}

impl Store {
    /// Opens an image, for this process only.
    pub fn open(path: &Path, options: Options) -> Result<Arc<Store>> {
        let path = &resolve(path)?;
        let image = take(path, true)?;
        let cache = options.cache_mib.max(4) * 1024;
        let readers = options.readers.max(1);
        let mut conn = schema::open(path, cache / 2)?;
        // `fsync` flushes only the log, so what it confirms is durable only in WAL mode.
        // In rollback mode SQLite makes a commit durable itself, but at
        // `synchronous = normal` it does not sync the directory after it removes the
        // journal: after a power cut the journal can come back and roll back a commit
        // that `fsync` confirmed. A writer also waits for every reader of such an
        // image. Images outside `mkfs`, such as a copy made by `vacuum into`, can be
        // in rollback mode; the docs say how to make one a log image.
        let mode: String = conn.query_row("pragma journal_mode", [], |r| r.get(0))?;
        if mode != "wal" {
            return Err(Error::Image(not_wal(path, &mode)));
        }
        let wal_pages = Arc::new(AtomicI32::new(0));
        let counter = wal_pages.clone();
        conn.wal_hook(Some(move |_: &mut rusqlite::hooks::Wal, pages| {
            counter.store(pages, Ordering::Relaxed);
            Ok(())
        }))?;
        let files: i64 = conn.query_row("select count(*) from inode", [], |r| r.get(0))?;
        // A file without a name is erased: the root has none, and is never one. A
        // directory that still holds names is not: they would go with it, and the
        // names of its files with them. Such an image is damaged, and `check` says so.
        let orphans: Vec<Ino> = conn
            .prepare(
                "select i.id from inode i where i.id != ? \
                 and not exists (select 1 from link l where l.child_id = i.id) \
                 and not exists (select 1 from link l where l.parent_id = i.id)",
            )?
            .query_map([ROOT as i64], |r| r.get::<_, i64>(0))?
            .map(|r| r.map(|i| i as Ino))
            .collect::<rusqlite::Result<_>>()?;
        if !orphans.is_empty() {
            info!(
                "erasing {} files deleted before the last stop",
                orphans.len()
            );
        }
        let subdirs: HashMap<Ino, u32> = conn
            .prepare(
                "select l.parent_id, count(*) from link l join inode c on c.id = l.child_id \
                 where c.mode & 61440 = 16384 group by l.parent_id",
            )?
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)? as Ino, r.get::<_, i64>(1)? as u32))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let pool = (0..readers)
            .map(|_| schema::open(path, cache / 2 / readers))
            .collect::<Result<Vec<_>>>()?;
        let mut wal_path = path.as_os_str().to_owned();
        wal_path.push("-wal");
        let wal_path = PathBuf::from(wal_path);
        let wal = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&wal_path)
            .map_err(|e| cannot_open(&wal_path, e))?;
        // The log may have just been created: its name must survive too.
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let dir = File::open(parent).map_err(|e| cannot_open(parent, e))?;
        dir.sync_all().map_err(|e| {
            Error::Image(format!("cannot sync directory {}: {e}", parent.display()))
        })?;

        let store = Arc::new(Store {
            path: path.to_owned(),
            writer: Mutex::new(Writer {
                conn,
                since: None,
                bytes: 0,
                subdirs: RefCell::default(),
            }),
            readers: Mutex::new(pool),
            reader_back: Condvar::new(),
            dirty: Mutex::new(Dirty {
                subdirs,
                ..Dirty::default()
            }),
            usage: Mutex::new(usage::Usage::new(&orphans)),
            wal,
            // Whatever the last run left in the log was not necessarily flushed.
            synced: Mutex::new(0),
            wal_pages,
            space: AtomicI64::new(0),
            files: AtomicI64::new(files),
            failed: AtomicI32::new(0),
            retain: AtomicBool::new(false),
            must_keep: AtomicBool::new(false),
            signals: Mutex::new(Signals {
                reap: orphans,
                ..Signals::default()
            }),
            wake: Condvar::new(),
            threads: Mutex::default(),
            image: Mutex::new(Some(image)),
        });
        let synced = {
            // Test seam: a refusal of the first sync of the log, for the image armed here.
            #[cfg(test)]
            let refused = armed(&FAIL_NEXT_OPEN_SYNC, path);
            #[cfg(not(test))]
            let refused = false;
            if refused {
                Err(std::io::Error::from_raw_os_error(libc::EIO).into())
            } else {
                fdatasync(&store.wal)
            }
        };
        if let Err(e) = synced {
            // The store is dropped on this return, with all its connections. The log is kept
            // under its second name, so the next start is refused: the kernel may have dropped
            // the pages of the log that this sync could not write, and a start would append
            // after them. See `keep_log`.
            {
                let w = lock(&store.writer);
                store.mark_failed(&e);
                store.retain.store(true, Ordering::Relaxed);
                store.keep_log(&w);
            }
            return Err(Error::Image(format!(
                "cannot sync {}: {e}",
                wal_path.display()
            )));
        }
        let spawn = |name: &'static str, run: fn(&Store)| {
            #[cfg(test)]
            {
                let armed =
                    lock(&FAIL_NEXT_SPAWN).take_if(|(p, n)| p.as_path() == path && *n == name);
                if armed.is_some() {
                    return Err(std::io::Error::from_raw_os_error(libc::EAGAIN));
                }
            }
            let store = store.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || run(&store))
        };
        for (name, run) in [
            ("flocon-janitor", Store::janitor as fn(&Store)),
            ("flocon-wal", Store::checkpointer),
        ] {
            match spawn(name, run) {
                Ok(thread) => lock(&store.threads).push(thread),
                Err(e) => {
                    // The threads started so far hold the store, and with it the lock on
                    // the image: they are ended and waited for before the error goes back.
                    store.join_threads();
                    return Err(e.into());
                }
            }
        }
        Ok(store)
    }

    /// Says whether `close` has begun. Changes are accepted until `close` takes the
    /// writer lock, and refused from then on. `close` may still be running when this
    /// returns true: it alone reports whether the image is consistent.
    pub fn is_closing(&self) -> bool {
        lock(&self.signals).closing
    }

    /// The `-wal` this store keeps beside the image, named as the store resolved it: beside
    /// the file a link leads to. A stop that cannot fold it leaves it there, and says so.
    pub fn log_path(&self) -> PathBuf {
        let mut log = self.path.as_os_str().to_owned();
        log.push("-wal");
        PathBuf::from(log)
    }

    /// Commits, flushes and folds the log into the image, which is then a single
    /// file again. Without this call the image is what a crash would leave. Fails
    /// when a reader keeps the log from being folded: the store then refuses every
    /// change, and the flushed log stays beside the image.
    pub fn close(&self) -> Result<()> {
        self.join_threads();
        let mut w = lock(&self.writer);
        let r = self.close_locked(&mut w);
        // Every error return leaves the kept name made, see `keep_pending`.
        if r.is_err() {
            self.keep_pending(&w);
        }
        r
    }

    /// The body of `close`, with the writer lock held through `w`.
    fn close_locked(&self, w: &mut Writer) -> Result<()> {
        self.running()?;
        self.commit(w)?;
        lock(&self.readers).clear();
        // A reader that still uses the log makes the copy busy: another program
        // reading the image, or a read in progress. SQLite waits for it up to the
        // busy timeout of the connections, then returns with pages still in the
        // log. Readers are Flocon's own and end, so the copy is tried again;
        // success is reported only once the log is empty.
        let copied = self.watch_in(
            w,
            (|| -> Result<bool> {
                w.conn.execute_batch("pragma synchronous = full;")?;
                for _ in 0..CLOSE_COPIES {
                    let (busy, log, done): (i64, i64, i64) =
                        w.conn
                            .query_row("pragma wal_checkpoint(truncate)", [], |r| {
                                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                            })?;
                    if busy == 0 && done == log {
                        return Ok(true);
                    }
                }
                Ok(false)
            })(),
        );
        let folded = match copied {
            Ok(folded) => folded,
            Err(e) => {
                let _ = self.stop_unfolded(w);
                return Err(e);
            }
        };
        if !folded {
            self.stop_unfolded(w)?;
            return Err(Error::Image(format!(
                "cannot fold the log of {} into the image: a reader still uses it",
                self.path.display()
            )));
        }
        // A flush by another thread may fail while this one runs: it does not take
        // the writer lock. The lock on `synced` waits for a flush in progress, and
        // no flush starts once `failed` is set, so the check below sees its outcome.
        let _synced = lock(&self.synced);
        self.running()?;
        self.failed.store(libc::EIO, Ordering::Release);
        self.wake_readers();
        // The last connection removes the log. Then only, others may come.
        w.conn = Connection::open_in_memory()?;
        lock(&self.image).take();
        Ok(())
    }

    /// Stops the store after its log could not be folded into the image. After a
    /// busy copy the log is flushed, so that its commits survive a power cut beside
    /// the image. After a failed copy it is not: the failure already set `failed`,
    /// and the flush is refused, so the log stays as the failure left it. Then every
    /// operation is refused, and the readers waiting for a connection are woken. The
    /// caller holds the writer lock, so no change is accepted meanwhile.
    fn stop_unfolded(&self, w: &Writer) -> Result<()> {
        let target = lock(&self.dirty).commits;
        let flushed = self.flush(target, Some(w));
        let _ = self
            .failed
            .compare_exchange(0, libc::EIO, Ordering::AcqRel, Ordering::Acquire);
        self.wake_readers();
        flushed
    }

    /// Wakes the readers waiting for a connection, so that they see `failed`. The
    /// lock on the pool makes the wake-up unmissable: a reader either sees `failed`
    /// before it waits, or is already waiting when this runs.
    fn wake_readers(&self) {
        drop(lock(&self.readers));
        self.reader_back.notify_all();
    }

    /// Ends the background threads and waits for them. They return at once and
    /// commit nothing, so a store that never came up holds no lock once this returns.
    fn join_threads(&self) {
        lock(&self.signals).closing = true;
        self.wake.notify_all();
        for thread in std::mem::take(&mut *lock(&self.threads)) {
            let _ = thread.join();
        }
    }

    fn writer(&self) -> Result<MutexGuard<'_, Writer>> {
        let w = lock(&self.writer);
        self.running()?;
        Ok(w)
    }

    /// Refuses with the errno that stopped the store, if it stopped.
    fn running(&self) -> Result<()> {
        match self.failed.load(Ordering::Acquire) {
            0 => Ok(()),
            errno => refuse(errno),
        }
    }

    /// Notes the errors after which nothing can be trusted any more. From then on
    /// every operation is refused with the errno of the first of them, as a disk
    /// that disappeared would do, or a disk that is full. The image keeps its last
    /// committed state. A damaged image is one of them: a change that was half done
    /// when its row turned out wrong must never be committed.
    fn watch<T>(&self, r: Result<T>) -> Result<T> {
        if let Err(e @ (Error::Sqlite(_) | Error::Io(_) | Error::Image(_))) = &r {
            if is_image_sync_failure(e) {
                // The caller holds no lock. The writer lock is taken here, as `watch_in` does
                // for a caller that holds it: no change and no restart of the log may be in progress
                // while the log is kept, see `stop_and_keep`.
                let w = lock(&self.writer);
                self.stop_and_keep(&w, e);
            } else {
                self.fail(e);
            }
        }
        r
    }

    /// `watch` for a caller that holds the writer lock, through `w`.
    fn watch_in<T>(&self, w: &Writer, r: Result<T>) -> Result<T> {
        if let Err(e @ (Error::Sqlite(_) | Error::Io(_) | Error::Image(_))) = &r {
            if is_image_sync_failure(e) {
                self.stop_and_keep(w, e);
            } else {
                self.fail(e);
            }
        }
        r
    }

    /// Sets `failed` with the errno of `e`, the first error only. From then on the writer
    /// lock refuses every change, and flushes are refused too. No log is kept under a second
    /// name for this failure, so the log beside the image is left to the connections: see `retain`.
    fn fail(&self, e: &Error) {
        if self.mark_failed(e) {
            self.retain.store(true, Ordering::Relaxed);
        }
    }

    /// Sets `failed` with the errno of `e` if it is not set yet, and says so. Returns whether
    /// this call set it.
    fn mark_failed(&self, e: &Error) -> bool {
        let first = self
            .failed
            .compare_exchange(0, e.errno(), Ordering::AcqRel, Ordering::Acquire)
            .is_ok();
        if first {
            error!(
                "the filesystem stops after an error on {}: {e}",
                self.path.display()
            );
        }
        first
    }

    /// Stops the store after a failed sync of the image, and keeps its log. `_w` is the
    /// writer lock, which proves that no change is in progress: a change is the only thing
    /// that writes the log or restarts it, and the copy of the log must not race one.
    /// `failed` is set first, so no change begins after the copy started, and no flush
    /// starts either. A flush that was in progress only syncs the log, which the copy does
    /// not change, so it is not waited for.
    fn stop_and_keep(&self, w: &Writer, e: &Error) {
        // SQLite reports a failed sync of the log made inside a commit with the same error as a
        // failed sync of the image, and does not say which file failed. The log is then never
        // folded or deleted by a connection, whether or not its name was kept: see `retain`.
        self.retain.store(true, Ordering::Relaxed);
        self.mark_failed(e);
        self.keep_log(w);
    }

    /// Called by `close` with the writer lock when it is about to return an error. A failed
    /// flush of the log that could not link its kept name has not made it yet: the copy is made
    /// here, before the error goes back, so that the name exists once a stop has returned. The
    /// lock on `synced` waits for a flush that is still linking, and the copy then finds the
    /// name made, see `copy_kept`.
    fn keep_pending(&self, w: &Writer) {
        // `synced` first: a flush that fails sets `must_keep` and links under it, so the flag read
        // here is the one that flush left.
        let _synced = lock(&self.synced);
        if self.must_keep.load(Ordering::Acquire) {
            self.copy_kept(w);
        }
    }

    /// Gives the log a second name, `KEPT_LOG`, when the sync of the image failed. The
    /// pages of a copy into the image are counted as copied, but the kernel dropped them
    /// with the failed sync, so the log is the only copy of the commits the image lacks.
    /// Two things then lose them: SQLite deletes the log when the last connection closes, and
    /// a program that closes the image last does so (the test
    /// `a_reader_that_closes_last_after_a_failed_image_sync_keeps_the_confirmed_commit`); and a
    /// start beside a reader finds the wal-index that says the copy was made, and copies
    /// nothing. Flocon's own connections do not delete the log after such a failure: `retain`.
    ///
    /// The kept name is a hard link to the same file, which costs no room, so it works on
    /// a full disk. It shares the file with the `-wal`: a program that writes the image,
    /// or restarts or truncates the log, changes both names. On a file system without hard
    /// links the log is copied instead (see `keep_copy`). Nothing replays the kept name:
    /// `take` refuses the image while it exists.
    ///
    /// Called with the writer lock held and `failed` set, see `stop_and_keep`: the copy below
    /// needs it. The link does not, see `link_kept`. A death before the link or the copy is
    /// complete keeps nothing whole, and the `-wal` is then the only copy.
    ///
    /// Stops only for a failed flush of the log, or a failed sync of the image. A stop for a
    /// reader still using the log keeps nothing, and neither does a copy that failed for space,
    /// which a start still opens (`copy_for_space_at_a_clean_stop_keeps_the_log`).
    ///
    /// Returns whether the log is kept: the name is whole, and the sync of its directory has
    /// made it durable. When it is not, the caller leaves the `-wal` beside the image to the
    /// connections (see `retain`). A name made while the directory sync fails is still there
    /// until a power cut, and the `-wal` keeps the same changes.
    fn keep_log(&self, w: &Writer) -> bool {
        match self.link_kept() {
            Some(durable) => durable,
            None => self.copy_kept(w),
        }
    }

    /// Gives the log its kept name as a hard link, and syncs the directory of the name. No
    /// writer lock is needed: the link is the same file, so a restart of the log changes both
    /// names, and the link is made at once. The flush that failed calls this while it holds
    /// `synced`, so a close, which waits for `synced`, finds the name made. Returns `None` when
    /// no link can be made, and otherwise whether the name is durable, as `keep_log` returns it.
    fn link_kept(&self) -> Option<bool> {
        let log = self.log_path();
        let kept = kept_log(&self.path);
        match link_log(&log, &kept) {
            Ok(()) => Some(self.sync_kept(&log, &kept)),
            // Kept by an earlier failure of this store: the name already holds the log, and its
            // directory was synced then.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Some(true),
            Err(_) => None,
        }
    }

    /// Gives the log its kept name as a copy, for a file system without hard links, which needs
    /// room. The copy needs the writer lock: a change that writes or restarts the log must not
    /// race it. Returns whether the name is durable, as `keep_log` returns it.
    fn copy_kept(&self, _w: &Writer) -> bool {
        let log = self.log_path();
        let kept = kept_log(&self.path);
        let partial = partial_log(&self.path);
        // Made by an earlier attempt of this store, whole and synced: see `link_kept`.
        if kept.symlink_metadata().is_ok() {
            return true;
        }
        if let Err(e) = keep_copy(&log, &partial, &kept) {
            error!(
                "cannot keep the log {} as {}: {e}. The copy {} may be incomplete: recover from the -wal beside the image, if it exists",
                log.display(),
                kept.display(),
                partial.display()
            );
            return false;
        }
        self.sync_kept(&log, &kept)
    }

    /// Syncs the directory of the kept name, once the name is whole. Only this can fail now.
    /// Returns whether the name is durable.
    fn sync_kept(&self, log: &Path, kept: &Path) -> bool {
        match sync_dir_of(&self.path) {
            Ok(()) => {
                error!(
                    "the log {} is kept as {}: the image is not opened again until it is recovered from a copy",
                    log.display(),
                    kept.display()
                );
                true
            }
            Err(e) => {
                self.retain.store(true, Ordering::Relaxed);
                error!(
                    "the log {} is kept as {}, but the sync of its directory failed: {e}. The name may not survive a power cut, so the -wal beside the image is kept too. While the kept name exists, the image is refused, and it is recovered from a copy as docs/durability.md says after a failed flush",
                    log.display(),
                    kept.display()
                );
                false
            }
        }
    }

    /// Runs a query that involves `ino` and nothing else that can change.
    fn view<T>(&self, ino: Ino, f: impl Fn(&Connection) -> Result<T>) -> Result<T> {
        self.view_with(ino, |conn, _| f(conn), |_, _| {})
    }

    /// Same, when the query also discovers other inodes. `found` lists them. The
    /// query gets the subdirectory counts, see `Dirty::subdirs`.
    fn view_with<T>(
        &self,
        ino: Ino,
        f: impl Fn(&Connection, &Counts<'_>) -> Result<T>,
        found: impl Fn(&T, &mut dyn FnMut(Ino)),
    ) -> Result<T> {
        self.running()?;
        let commits = {
            let dirty = lock(&self.dirty);
            (!dirty.inodes.contains(&ino)).then_some(dirty.commits)
        };
        if let Some(commits) = commits {
            let counts = Counts {
                store: self,
                pending: None,
                read: Cell::new(false),
                learned: RefCell::default(),
            };
            let r = self.read(|conn| f(conn, &counts));
            let Ok(value) = &r else {
                return self.watch(r);
            };
            // An inode met on the way may have been dirty when the query began. A
            // value taken from the committed state is only good if no commit came in
            // between. Other queries are good without that, as before.
            let mut clean = true;
            let mut dirty = lock(&self.dirty);
            let mut any = false;
            found(value, &mut |i| {
                any = true;
                clean &= !dirty.inodes.contains(&i);
            });
            if clean && (dirty.commits == commits || (!any && !counts.read.get())) {
                // What the query read from the snapshot is the state of `commits`
                // only if no commit came in: then it is remembered.
                if dirty.commits == commits {
                    for learned in counts.learned.take() {
                        dirty.remember(learned);
                    }
                }
                return r;
            }
        }
        let w = self.writer()?;
        let counts = Counts {
            store: self,
            pending: Some(&w.subdirs),
            read: Cell::new(false),
            learned: RefCell::default(),
        };
        let r = f(&w.conn, &counts);
        self.watch_in(&w, r)
    }

    /// Reads committed data, on a connection of the pool. Waits for one if needed.
    fn read<T>(&self, f: impl Fn(&Connection) -> Result<T>) -> Result<T> {
        let conn = {
            let mut pool = lock(&self.readers);
            loop {
                // Checked before a connection is taken: a stopped store serves nothing, not even from its pool.
                if let Err(e) = self.running() {
                    // A waiter refused here takes no connection, so it passes on no
                    // wake-up: the others would sleep for ever. Wake them all.
                    self.reader_back.notify_all();
                    return Err(e);
                }
                if let Some(conn) = pool.pop() {
                    break conn;
                }
                pool = self
                    .reader_back
                    .wait(pool)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };
        // All the statements of one query must see the same commit.
        let r = (|| {
            conn.prepare_cached("begin")?.execute([])?;
            let r = f(&conn);
            conn.prepare_cached("commit")?.execute([])?;
            r
        })();
        lock(&self.readers).push(conn);
        self.reader_back.notify_one();
        r
    }

    /// Applies a change. `f` must refuse before it modifies anything: nothing is
    /// rolled back when it returns an errno. `bytes` is how much it will store.
    fn mutate<T>(&self, bytes: u64, f: impl FnOnce(&Tx<'_>) -> Result<T>) -> Result<T> {
        self.mutate_with(|_| Ok(bytes), f)
    }

    /// Same, where the bytes are counted by `bytes` from the connection of the writer,
    /// under its lock: they depend on the blocks as they are at that moment.
    fn mutate_with<T>(
        &self,
        bytes: impl FnOnce(&Connection) -> Result<u64>,
        f: impl FnOnce(&Tx<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut w = self.writer()?;
        let bytes = self.watch_in(&w, bytes(&w.conn))?;
        if bytes > 0 {
            self.reserve(&mut w, bytes)?;
        }
        if w.since.is_none() {
            let r = w
                .conn
                .prepare_cached("begin immediate")
                .and_then(|mut s| s.execute([]));
            self.watch_in(&w, r.map_err(Error::from))?;
            w.since = Some(Instant::now());
            lock(&self.signals).open = true;
            self.wake.notify_all();
        }
        let before = w.conn.total_changes();
        let tx = Tx {
            conn: &w.conn,
            touched: RefCell::default(),
            store: self,
            subdirs: &w.subdirs,
        };
        let r = f(&tx);
        let touched = tx.touched.into_inner();
        if matches!(r, Err(Error::Errno(_))) {
            debug_assert_eq!(before, w.conn.total_changes(), "refused after a change");
        }
        lock(&self.dirty).inodes.extend(touched);
        let r = self.watch_in(&w, r)?;
        w.bytes += bytes;
        if w.bytes >= COMMIT_BYTES || w.since.is_some_and(|t| t.elapsed() >= COMMIT_INTERVAL) {
            self.commit(&mut w)?;
        }
        Ok(r)
    }

    /// Commits the open transaction, if any. This makes it visible to readers and
    /// safe from a crash of this process, not from a crash of the machine.
    fn commit(&self, w: &mut Writer) -> Result<()> {
        if w.since.take().is_none() {
            return Ok(());
        }
        w.bytes = 0;
        // The lock is held through the commit, and the counts change under it: a
        // reader that reads `commits` before and after its query must never see
        // rows of this commit with the counts of the one before. Nothing waits for
        // a reader while it is held.
        let mut dirty = lock(&self.dirty);
        let r = w
            .conn
            .prepare_cached("commit")
            .and_then(|mut s| s.execute([]));
        self.watch_in(w, r.map_err(Error::from))?;
        for (dir, delta) in w.subdirs.borrow_mut().drain() {
            let count = i64::from(dirty.subdirs.get(&dir).copied().unwrap_or(0)) + delta;
            let count =
                u32::try_from(count).expect("a directory has a negative count of subdirectories");
            if count == 0 {
                dirty.subdirs.remove(&dir);
            } else {
                dirty.subdirs.insert(dir, count);
            }
        }
        let d = &mut *dirty;
        // The inodes this transaction touched may have other names now: a listing
        // of a directory it changed is forgotten, and read again when it is needed.
        for ino in &d.inodes {
            if let Some(list) = d.listings.remove(ino) {
                d.listed -= listing_weight(&list);
            }
        }
        d.commits += 1;
        // Keeps some capacity, not the peak of a large transaction.
        d.inodes.clear();
        dirty.inodes.shrink_to(1024);
        drop(dirty);
        self.space.store(0, Ordering::Relaxed);
        if self.wal_pages.load(Ordering::Relaxed) >= WAL_HARD {
            // The background copy lost the race against writers: finish it while
            // they wait, and the log starts over from its beginning.
            let r = w
                .conn
                .query_row("pragma wal_checkpoint(restart)", [], |_| Ok(()));
            self.watch_in(w, r.map_err(Error::from))?;
            self.wal_pages.store(0, Ordering::Relaxed);
        }
        let mut signals = lock(&self.signals);
        signals.open = false;
        signals.shrink = true;
        if self.wal_pages.load(Ordering::Relaxed) >= WAL_SOFT {
            signals.checkpoint = true;
            self.wake.notify_all();
        }
        Ok(())
    }

    /// Makes everything done so far survive a crash of the machine.
    pub fn sync(&self) -> Result<()> {
        let mut w = self.writer()?;
        self.commit(&mut w)?;
        let target = lock(&self.dirty).commits;
        drop(w);
        self.flush(target, None)
    }

    /// Same, for one file. Others only follow if they share its transaction.
    pub fn sync_inode(&self, ino: Ino) -> Result<()> {
        let committed = {
            let dirty = lock(&self.dirty);
            (!dirty.inodes.contains(&ino)).then_some(dirty.commits)
        };
        match committed {
            Some(target) => {
                self.running()?;
                self.flush(target, None)
            }
            None => self.sync(),
        }
    }

    /// Makes the commits up to `target` survive a power cut. `held` is the writer lock, when
    /// the caller holds it. A failed flush keeps its log under the kept name, see `link_kept`
    /// and `copy_kept`.
    fn flush(&self, target: u64, held: Option<&Writer>) -> Result<()> {
        let mut synced = lock(&self.synced);
        // A flush that failed while we waited: the kernel has forgotten the pages it
        // could not write, so trying again would succeed for lost data.
        self.running()?;
        // Those who waited for the lock are often served by whoever held it.
        if *synced >= target {
            return Ok(());
        }
        let reached = lock(&self.dirty).commits;
        // After a failed flush the kernel forgets what it could not write, so
        // trying again would wrongly succeed. Everything that a failure makes visible comes
        // before `failed` is set, all of it under `synced`: a flush that waits for `synced` then
        // sees `failed` and does not sync again, and a caller that sees `failed`, such as the
        // exit of the server in `main`, which does not close the store, finds the name made or
        // the copy pending.
        if let Err(e) = fdatasync(&self.wal) {
            // A failed flush never lets a connection fold or delete the log, whether or not a name
            // was made: the kernel dropped the pages that the flush could not write.
            self.must_keep.store(true, Ordering::Release);
            self.retain.store(true, Ordering::Relaxed);
            // The link needs no writer lock. A close waits for `synced`, so each caller that gets
            // this error finds the name made. Only a copy needs the writer lock, which a change or
            // a close may hold: it is taken once `synced` is released, and `keep_pending` makes the
            // copy if a close returns first.
            let linked = self.link_kept();
            self.mark_failed(&e);
            drop(synced);
            if linked.is_none() {
                match held {
                    Some(w) => {
                        self.copy_kept(w);
                    }
                    None => {
                        let w = lock(&self.writer);
                        self.copy_kept(&w);
                    }
                }
            }
            return Err(e);
        }
        *synced = reached;
        Ok(())
    }

    /// Refuses with `ENOSPC` while there is still room for the log: once the disk
    /// of the host is full, the open transaction is lost.
    ///
    /// The host's free space only counts what is written. The room granted to the
    /// open transaction is not written yet, so reading the free space while it is
    /// open would count that room twice. The transaction is therefore committed
    /// before the free space is read again: its data is then in the log and counted
    /// by the host, and nothing is subtracted for it. Without that, a transaction
    /// could take up to `COMMIT_BYTES` more than the disk has.
    fn reserve(&self, w: &mut Writer, bytes: u64) -> Result<()> {
        // Data is written to the log, then to the image. `bytes` holds what the change
        // stores and what it rewrites of the blocks it cuts.
        let need = 2 * bytes as i64 + SLACK;
        if self.space.fetch_sub(need, Ordering::Relaxed) >= need {
            return Ok(());
        }
        if w.since.is_some() {
            self.commit(w)?;
        }
        let free = self.host_free()?;
        self.space.store(free - need, Ordering::Relaxed);
        if free < need {
            refuse(libc::ENOSPC)
        } else {
            Ok(())
        }
    }

    /// What the disk of the host has left, minus the reserve.
    fn host_free(&self) -> Result<i64> {
        let mut st = unsafe { std::mem::zeroed::<libc::statvfs64>() };
        if unsafe { libc::fstatvfs64(self.wal.as_raw_fd(), &mut st) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok((st.f_bavail * st.f_frsize) as i64 - RESERVE)
    }

    /// Bytes in use, and bytes that can still be written.
    pub fn space(&self) -> Result<(u64, u64)> {
        let (pages, free) = {
            let w = self.writer()?;
            let pragma = |name| {
                w.conn
                    .pragma_query_value(None, name, |r| r.get::<_, i64>(0))
            };
            (
                pragma("page_count")? as u64,
                pragma("freelist_count")? as u64,
            )
        };
        let page = schema::PAGE_SIZE as u64;
        let available = self.host_free()?.max(0) as u64 + free * page;
        Ok(((pages - free) * page, available))
    }

    /// Files in use, and the numbers a new file can still take. A number is the row ID
    /// of its inode, and SQLite gives a new row the number after the highest one in use,
    /// so the numbers left are those above it, up to the largest 64-bit integer. Freed
    /// numbers below it are not given again, and count as neither.
    pub fn inodes(&self) -> Result<(u64, u64)> {
        let w = self.writer()?;
        let highest: i64 = w
            .conn
            .query_row("select coalesce(max(id), 0) from inode", [], |r| r.get(0))?;
        let used = self.files.load(Ordering::Relaxed);
        Ok((used as u64, (i64::MAX - highest) as u64))
    }

    /// Background thread: commits what waited long enough, erases deleted files,
    /// and gives space back to the host.
    fn janitor(&self) {
        // Refusals are for those who asked; the others are logged by `watch`.
        while self.janitor_round().is_ok() {}
        debug!("janitor stopped");
    }

    /// Waits for something to do, then does one round of the background work:
    /// erase files, commit, shrink the image.
    fn janitor_round(&self) -> Result<()> {
        let batch = {
            let mut s = lock(&self.signals);
            while !s.closing && s.reap.is_empty() && !s.open && !s.shrink {
                s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
            }
            if s.reap.is_empty() && !s.closing {
                s = self
                    .wake
                    .wait_timeout(s, COMMIT_INTERVAL / 4)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
            if s.closing {
                return refuse(libc::ESHUTDOWN);
            }
            std::mem::take(&mut s.reap)
        };
        for ino in batch {
            while !self.erase_some(ino)? {
                if lock(&self.signals).closing {
                    return refuse(libc::ESHUTDOWN);
                }
            }
        }
        let mut w = self.writer()?;
        if w.since.is_some_and(|t| t.elapsed() >= COMMIT_INTERVAL) {
            self.commit(&mut w)?;
        }
        // Only when nobody is writing: it takes the writer for a while.
        if w.since.is_none() {
            let more = self.shrink(&w)?;
            lock(&self.signals).shrink = more;
        }
        Ok(())
    }

    /// Returns some free pages to the host when they make up a good part of the
    /// image. The rest is kept: files to come will need it. Returns true if there
    /// is more to do.
    fn shrink(&self, w: &Writer) -> Result<bool> {
        let pragma = |name| {
            w.conn
                .pragma_query_value(None, name, |r| r.get::<_, i64>(0))
        };
        let r = (|| {
            let (pages, free) = (pragma("page_count")?, pragma("freelist_count")?);
            let excess = free > 4096 && free > pages / 4;
            if excess {
                // Each step frees one page, so it must be run to its end.
                let mut vacuum = w.conn.prepare_cached("pragma incremental_vacuum(2048)")?;
                let mut steps = vacuum.query([])?;
                while steps.next()?.is_some() {}
            }
            Ok(excess)
        })();
        self.watch_in(w, r)
    }

    /// Background thread: copies the log back to the image.
    fn checkpointer(&self) {
        let run = || -> Result<()> {
            let conn = schema::open(&self.path, 1024)?;
            loop {
                {
                    let mut s = lock(&self.signals);
                    while !s.closing && !s.checkpoint {
                        s = self.wake.wait(s).unwrap_or_else(|e| e.into_inner());
                    }
                    if s.closing {
                        return Ok(());
                    }
                    s.checkpoint = false;
                }
                // Once the store has failed, the log is not folded into the image: a failed flush
                // leaves what it could not write in the log, and `retain` keeps the log for recovery.
                self.running()?;
                let start = Instant::now();
                let (log, done): (i64, i64) =
                    conn.query_row("pragma wal_checkpoint(passive)", [], |r| {
                        Ok((r.get(1)?, r.get(2)?))
                    })?;
                debug!(
                    "copied {done} of {log} pages of the log in {:?}",
                    start.elapsed()
                );
            }
        };
        let _ = self.watch(run());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Empty directories are remembered too, so the budget must bound them: each
    /// listing costs at least one, and no more than the budget is kept.
    #[test]
    fn remembered_listings_stay_within_the_budget_even_when_empty() {
        let mut dirty = Dirty::default();
        for dir in 1..=(2 * LISTED_MAX as Ino) {
            dirty.remember(Learned::Listing(dir, Arc::new(Vec::new())));
        }
        assert_eq!(dirty.listings.len(), LISTED_MAX);
        assert_eq!(dirty.listed, LISTED_MAX);
    }

    /// A process being spawned holds a duplicate of the descriptor until it runs
    /// its program. Closing the image must free it all the same.
    #[test]
    fn a_closed_image_is_free_even_while_a_duplicate_descriptor_lives() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let duplicate = lock(&store.image).as_ref().unwrap().try_clone().unwrap();
        store.close().unwrap();
        let reopened = Store::open(&path, Options::default()).unwrap();
        reopened.close().unwrap();
        drop(duplicate);
    }

    /// A flush that waits for a failed one passed its checks before the failure,
    /// then takes the lock. The kernel forgot the pages it could not write, so the
    /// second `fdatasync` would succeed and acknowledge lost data.
    #[test]
    fn a_flush_that_waits_for_a_failed_one_fails_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        // What `sync` does before it flushes: a commit that is not on the disk yet.
        let target = {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
            lock(&store.dirty).commits
        };
        // The first flush stops inside its `fdatasync`, holding `synced`, until released.
        let (paused, entered) = std::sync::mpsc::channel();
        let (resume, released) = std::sync::mpsc::channel::<()>();
        let hook = move || {
            paused.send(()).unwrap();
            released.recv().unwrap();
        };
        lock(&FAIL_NEXT_SYNC).push((store.wal.as_raw_fd(), Box::new(hook)));
        std::thread::scope(|s| {
            let first = s.spawn(|| store.flush(target, None));
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let second = s.spawn(|| store.flush(target, None));
            // Long enough for the second flush to block on `synced`.
            std::thread::sleep(Duration::from_millis(100));
            resume.send(()).unwrap();
            assert!(first.join().unwrap().is_err(), "the flush the disk refused");
            match second.join().unwrap() {
                Err(Error::Errno(n)) => assert_eq!(n, libc::EIO),
                other => panic!("a flush that waited for a failed one returned {other:?}"),
            }
        });
    }

    /// `close` decides that the store is still good only after the flushes in
    /// progress have ended. A flush that fails meanwhile must make `close` fail:
    /// the flush does not take the writer lock, so `close` can run while it is held.
    #[test]
    fn a_close_that_meets_a_failing_flush_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        let target = {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
            lock(&store.dirty).commits
        };
        let (paused, entered) = std::sync::mpsc::channel();
        let (resume, released) = std::sync::mpsc::channel::<()>();
        store.fail_next_flush(move || {
            paused.send(()).unwrap();
            released.recv().unwrap();
        });
        std::thread::scope(|s| {
            let flush = s.spawn(|| store.flush(target, None));
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let close = s.spawn(|| store.close());
            // Long enough for a close that does not wait to finish: it would see
            // the store as good, and return.
            std::thread::sleep(Duration::from_millis(100));
            resume.send(()).unwrap();
            assert!(flush.join().unwrap().is_err(), "the flush the disk refused");
            assert!(
                close.join().unwrap().is_err(),
                "close returned Ok after a flush of its log failed"
            );
        });
    }

    /// A reader that still uses the log keeps its copy busy, so a stop cannot fold
    /// it. A stop that reports success must have copied every commit into the
    /// image: one that left them in `<image>-wal` loses them for whoever copies the
    /// image alone. A stop that fails must refuse every change and wake the readers
    /// waiting for a connection, and the commits must stay in the log, flushed,
    /// beside the image.
    #[test]
    fn a_stop_that_cannot_fold_the_log_fails_or_leaves_the_image_whole() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        // One connection: a second reader then waits for it.
        let options = Options {
            readers: 1,
            ..Options::default()
        };
        let store = Store::open(&path, options).unwrap();
        let (inside, entered) = std::sync::mpsc::channel();
        let (leave, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        std::thread::scope(|s| {
            let reader = s.spawn(|| {
                store.read(|conn| {
                    // The snapshot starts with the first statement.
                    conn.query_row("select count(*) from inode", [], |_| Ok(()))?;
                    inside.send(()).unwrap();
                    lock(&released).recv().unwrap();
                    Ok(())
                })
            });
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let new = New {
                mode: libc::S_IFREG | 0o644,
                ..New::default()
            };
            store.create(ROOT, b"f", &new).unwrap();
            // Waits for the only connection, which the first reader holds. Its answer
            // is awaited before the reader is released: a stop that does not wake it
            // then shows as a timeout, not as a hang.
            let (answered, refused) = std::sync::mpsc::channel();
            let shared = &store;
            let waiting = s.spawn(move || answered.send(shared.read(|_| Ok(())).is_err()).unwrap());
            std::thread::sleep(Duration::from_millis(100));
            let closed = store.close();
            let refused = refused.recv_timeout(Duration::from_secs(10));
            leave.send(()).unwrap();
            reader.join().unwrap().unwrap();
            waiting.join().unwrap();
            assert!(
                refused.is_ok_and(|refused| refused),
                "a read that waited for a connection was not refused by the stop"
            );
            let copies = tempfile::tempdir().unwrap();
            let copy = copies.path().join("image");
            std::fs::copy(&path, &copy).unwrap();
            assert!(
                !kept_log(&path).exists(),
                "a stop that only waited for a reader kept its log: it is not a failed sync"
            );
            match closed {
                Ok(()) => {
                    let wal =
                        PathBuf::from(format!("{}-wal", path.canonicalize().unwrap().display()));
                    let left = wal.metadata().map_or(0, |m| m.len());
                    assert_eq!(
                        left, 0,
                        "close reported success with commits left in the log"
                    );
                    let alone = Store::open(&copy, Options::default()).unwrap();
                    assert!(
                        alone.lookup(ROOT, b"f").unwrap().is_some(),
                        "close reported success, but the image alone lacks a commit"
                    );
                }
                Err(_) => {
                    // Every commit is on the disk: the flush of the stop recorded them all.
                    assert!(
                        *lock(&store.synced) == lock(&store.dirty).commits,
                        "a failed stop did not flush its log"
                    );
                    assert!(
                        store.create(ROOT, b"g", &new).is_err(),
                        "a change was accepted after a failed stop"
                    );
                    std::fs::copy(
                        format!("{}-wal", path.canonicalize().unwrap().display()),
                        format!("{}-wal", copy.display()),
                    )
                    .unwrap();
                    let alone = Store::open(&copy, Options::default()).unwrap();
                    assert!(
                        alone.lookup(ROOT, b"f").unwrap().is_some(),
                        "a failed stop left a commit neither in the image nor in its log"
                    );
                }
            }
        });
    }

    /// Copies the log into the image as the checkpointer does, and records a failure
    /// as the checkpointer does. Returns busy, the pages of the log and the pages copied.
    fn checkpoint(store: &Store) -> Result<(i64, i64, i64)> {
        let r = {
            let w = store.writer()?;
            w.conn
                .query_row("pragma wal_checkpoint(passive)", [], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                })
                .map_err(Error::from)
        };
        store.watch(r)
    }

    /// The data of `a`, which the tests below confirm. Its blocks are written only by
    /// the first transaction, so a later one does not rewrite the pages that hold them.
    static DATA: [u8; 64 << 10] = [0xab; 64 << 10];

    /// Whether the image holds `a` with its data, read through `store`.
    fn holds_data_of_a(store: &Store) -> bool {
        let Some(a) = store.lookup(ROOT, b"a").unwrap() else {
            return false;
        };
        let mut got = Vec::new();
        store.read_file(a.ino, 0, DATA.len(), &mut got).is_ok() && got == DATA
    }

    /// Where the two tests below start. `a` with its data is confirmed by `sync`. A
    /// reader holds a snapshot that has `a` but not `b`, and `b` is confirmed too. The
    /// copy that the reader allows then puts `a`'s pages into the image without syncing
    /// the image: SQLite counts them copied. Returns the image as the disk holds it
    /// before that copy, which is what a failed sync of the image leaves, and the
    /// reader, still open.
    fn partly_copied_image() -> (
        tempfile::TempDir,
        PathBuf,
        Arc<Store>,
        rusqlite::Connection,
        Vec<u8>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        // `create` synced the image, so this is what the disk holds.
        let on_disk = std::fs::read(&path).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let a = store.create(ROOT, b"a", &new).unwrap();
        store.write_file(a.ino, 0, &DATA, false).unwrap();
        store.sync().unwrap();
        let reader = rusqlite::Connection::open(&path).unwrap();
        reader
            .execute_batch("begin; select count(*) from inode")
            .unwrap();
        store.create(ROOT, b"b", &new).unwrap();
        store.sync().unwrap();
        let (_, log, copied) = checkpoint(&store).unwrap();
        assert!(
            0 < copied && copied < log,
            "the reader should hold back the copy: {copied} of {log} pages were copied"
        );
        reader.execute_batch("commit").unwrap();
        assert!(
            holds_data_of_a(&store),
            "the data of a is there before the failure"
        );
        (dir, path, store, reader, on_disk)
    }

    /// The control for the two tests below: the same reader, attached as the last one,
    /// and the copy then succeeds. Every commit that was confirmed is in the image
    /// once the stop has folded the log, so nothing is lost.
    #[test]
    fn a_reader_that_closes_last_keeps_a_confirmed_commit_when_the_image_sync_succeeds() {
        let (_dir, path, store, reader, _on_disk) = partly_copied_image();
        let log = format!("{}-wal", path.display());
        // A reader that runs a query is attached to the image: until then SQLite has not opened
        // the log for it, so it does not keep the log from the store's own connections.
        let last = rusqlite::Connection::open(&path).unwrap();
        last.execute_batch("begin; select count(*) from inode; commit")
            .unwrap();
        drop(reader);
        checkpoint(&store).unwrap();
        store.close().unwrap();
        drop(store);
        assert!(
            Path::new(&log).exists(),
            "the store's connections deleted the log while a reader was attached: the reader was not attached"
        );
        drop(last);
        assert!(
            !Path::new(&log).exists(),
            "the last reader did not delete the log: it was not the last to close"
        );
        let reopened = Store::open(&path, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&reopened),
            "the confirmed data of a is lost"
        );
    }

    /// What docs/durability.md tells a user to do after a failed flush: copy the image
    /// and its log as a pair first. The copy still has the confirmed data, and a start
    /// and a clean stop of the copy bring it into the image.
    #[test]
    fn a_copy_of_the_image_and_its_log_after_a_failed_image_sync_keeps_a_confirmed_commit() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        drop(reader);
        let image = store.path.clone();
        let restore = image.clone();
        lock(&vfs::FAIL_NEXT_IMAGE_SYNC).push((
            image,
            Box::new(move || std::fs::write(&restore, &on_disk).unwrap()),
        ));
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        // Taken before the process lets go of the image. Dropping the store does not copy the
        // log into the image or delete it: its connections keep it, as `retain` says.
        let copies = tempfile::tempdir().unwrap();
        let copy = copies.path().join("image");
        std::fs::copy(&path, &copy).unwrap();
        std::fs::copy(
            format!("{}-wal", path.display()),
            format!("{}-wal", copy.display()),
        )
        .unwrap();
        drop(store);
        let copied = Store::open(&copy, Options::default()).unwrap();
        assert!(holds_data_of_a(&copied), "the copy does not read the log");
        copied.close().unwrap();
        drop(copied);
        let reopened = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&reopened),
            "the clean stop of the copy lost the data"
        );
    }

    /// Fails the next sync of the image as the disk would: the image is left as it was
    /// before the copy, and the sync reports `EIO`.
    fn fail_image_sync(store: &Store, on_disk: Vec<u8>) {
        let image = store.path.clone();
        lock(&vfs::FAIL_NEXT_IMAGE_SYNC).push((
            image.clone(),
            Box::new(move || std::fs::write(&image, &on_disk).unwrap()),
        ));
    }

    /// Opening an image whose sync failed is refused, and the refusal names the kept log.
    fn refused_with_kept_log(path: &Path) {
        match Store::open(path, Options::default()) {
            Ok(_) => panic!("an image whose log was kept opened"),
            Err(Error::Image(msg)) => assert!(msg.contains(KEPT_LOG), "{msg}"),
            Err(e) => panic!("the refusal is not an image error: {e}"),
        }
    }

    /// Copies the image and its kept log to a new place as a pair, the way the docs say
    /// to recover. The copy has the log under its own `-wal` name. The directory is
    /// returned so that it lives as long as the copy.
    fn copy_of_the_pair(path: &Path) -> (tempfile::TempDir, PathBuf) {
        let copies = tempfile::tempdir().unwrap();
        let copy = copies.path().join("image");
        std::fs::copy(path, &copy).unwrap();
        std::fs::copy(kept_log(path), format!("{}-wal", copy.display())).unwrap();
        (copies, copy)
    }

    /// A reader that closes last after a failed sync of the image deletes the log, and
    /// the image it leaves lacks the confirmed data of `a`. The log that the failed sync
    /// kept still holds it: the image is refused, and a copy of the pair has the data.
    /// Before, the data was lost silently: docs/durability.md, "after a failed flush".
    #[test]
    fn a_reader_that_closes_last_after_a_failed_image_sync_keeps_the_confirmed_commit() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        drop(reader);
        fail_image_sync(&store, on_disk);
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        // A reader of the image, attached while the store lets go of it, and the last connection
        // to close: SQLite's own close then copies the log and deletes it.
        let last = rusqlite::Connection::open(&path).unwrap();
        last.execute_batch("begin; select count(*) from inode; commit")
            .unwrap();
        drop(store);
        drop(last);
        assert!(
            !Path::new(&format!("{}-wal", path.display())).exists(),
            "the closing reader did not delete the log: the case is not reproduced"
        );
        refused_with_kept_log(&path);
        let (_copies, copy) = copy_of_the_pair(&path);
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&recovered),
            "the kept log does not hold the confirmed data of a"
        );
    }

    /// A start beside a reader after a failed sync of the image. The reader is still
    /// attached, and the wal-index it shares says that the copy was made, so a start
    /// would copy nothing of the log and the frames of `a` would be lost. The start is
    /// refused instead, and the copy of the pair has the data.
    #[test]
    fn a_restart_beside_a_reader_after_a_failed_image_sync_is_refused_and_keeps_the_log() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        fail_image_sync(&store, on_disk);
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        drop(store);
        refused_with_kept_log(&path);
        let (_copies, copy) = copy_of_the_pair(&path);
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&recovered),
            "the kept log does not hold the confirmed data of a"
        );
        drop(reader);
    }

    /// The same failure with no reader at all. SQLite would delete the log when the last
    /// connection closes, and the image would lack the confirmed data of `a`. Flocon's own
    /// connections no longer delete it after a failed sync, so the log stays beside the image,
    /// and the kept name holds it too.
    #[test]
    fn a_stop_after_a_failed_image_sync_with_no_reader_keeps_the_confirmed_commit() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        drop(reader);
        fail_image_sync(&store, on_disk);
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        drop(store);
        assert!(
            Path::new(&format!("{}-wal", path.display())).exists(),
            "the last connection of the store deleted the log of a failed sync"
        );
        refused_with_kept_log(&path);
        let (_copies, copy) = copy_of_the_pair(&path);
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&recovered),
            "the kept log does not hold the confirmed data of a"
        );
    }

    /// `keep_copy` is what a file system without hard links gets instead of the link. The
    /// copy appears under its kept name only when it is whole: the partial name is gone
    /// after a success. A name that exists is never overwritten, and a failure leaves the
    /// partial copy in place, so that `take` keeps refusing the image.
    #[test]
    fn a_kept_copy_of_the_log_is_whole_and_never_overwrites_a_name_that_exists() {
        let dir = tempfile::tempdir().unwrap();
        let (log, partial, kept) = (
            dir.path().join("log"),
            dir.path().join("partial"),
            dir.path().join("kept"),
        );
        std::fs::write(&log, b"the log").unwrap();
        keep_copy(&log, &partial, &kept).unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), b"the log");
        assert!(!partial.exists(), "a finished copy left its partial name");
        std::fs::write(&log, b"a newer log").unwrap();
        assert!(
            keep_copy(&log, &partial, &kept).is_err(),
            "an existing name was reused"
        );
        assert_eq!(
            std::fs::read(&kept).unwrap(),
            b"the log",
            "the kept log was overwritten"
        );
        assert!(
            partial.exists(),
            "a failed copy removed its partial name, and the image would open again"
        );
    }

    /// The error SQLite reports for a failed sync of the image.
    fn image_sync_error() -> Error {
        Error::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_IOERR_FSYNC),
            None,
        ))
    }

    /// A failed flush returns its error with the kept name already made, even while a change
    /// holds the writer lock: the name is a link, made under the lock on `synced`, which needs
    /// no writer lock. A kill or an exit after the error then leaves the log under its name.
    #[test]
    fn a_failed_flush_keeps_its_log_while_the_writer_lock_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        let target = {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
            lock(&store.dirty).commits
        };
        // A change in progress, or a close, holds the writer lock while the flush fails.
        let change = store.writer().unwrap();
        store.fail_next_flush(|| {});
        let shared = &store;
        std::thread::scope(|s| {
            let (done, finished) = std::sync::mpsc::channel();
            s.spawn(move || done.send(shared.flush(target, None).is_err()).unwrap());
            // A flush that needed the writer lock would wait here: the timeout turns that into a failure.
            let finished = finished.recv_timeout(Duration::from_secs(10));
            let kept = kept_log(&store.path).exists();
            // Released before the assertions, so that a failure does not leave the flush waiting.
            drop(change);
            assert!(
                matches!(finished, Ok(true)),
                "the flush did not return its error while the writer lock was held: {finished:?}"
            );
            assert!(
                kept,
                "the flush returned its error without the kept name, while the writer lock was held"
            );
        });
    }

    /// A close that returns the error of a failed flush has the kept name made first, also when
    /// the flush could not link it: the copy is then the only way to the name, and `close` makes
    /// it. The failure is set directly, with no flush to race. The name is a copy here, the way
    /// `keep_pending` makes it: without `keep_pending` the close returns its error with no name
    /// beside the image.
    #[test]
    fn a_close_after_a_failed_flush_without_hard_links_makes_the_kept_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        store.sync().unwrap();
        // What a failed flush sets, in the order it sets it, but without its link.
        store.must_keep.store(true, Ordering::Release);
        store.retain.store(true, Ordering::Relaxed);
        store.mark_failed(&Error::Errno(libc::EIO));
        assert!(
            store.close().is_err(),
            "close returned Ok after a flush of its log failed"
        );
        assert!(
            kept_log(&store.path).exists(),
            "close returned its error before the kept name of the failed flush existed"
        );
    }

    /// The background copy of the log into the image does not run once the store has failed: it
    /// would fold into the image what the failed flush left in the log. The checkpointer is
    /// asked to run on a failed store and must return at once. Without the check it copies the
    /// log, then waits for the next request for ever, so the run is given a timeout and released.
    #[test]
    fn a_failed_store_does_not_copy_its_log_into_the_image_in_the_background() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        store.sync().unwrap();
        // A commit that is not flushed: its frames are in the log, and a copy would move them.
        store.create(ROOT, b"g", &new).unwrap();
        {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
        }
        store.mark_failed(&Error::Errno(libc::EIO));
        // The checkpointer of `open` would take the request: it ends first, and the request is
        // then made to a checkpointer of this test alone.
        store.join_threads();
        {
            let mut signals = lock(&store.signals);
            signals.closing = false;
            signals.checkpoint = true;
        }
        let shared = &store;
        std::thread::scope(|s| {
            let (done, finished) = std::sync::mpsc::channel();
            s.spawn(move || {
                shared.checkpointer();
                let _ = done.send(());
            });
            let finished = finished.recv_timeout(Duration::from_secs(10));
            // Released whatever the outcome, so that the thread can end before the scope does.
            lock(&store.signals).closing = true;
            store.wake.notify_all();
            assert!(
                finished.is_ok(),
                "the background copy ran after the store failed, and waited for more work"
            );
        });
        store.join_threads();
    }

    /// A failed sync of the image that another thread reports while a change holds the
    /// writer lock. Until the change has ended, the store is not stopped and the log is not
    /// kept: a change may restart the log, and a copy made meanwhile would be torn.
    #[test]
    fn a_failed_image_sync_waits_for_a_change_in_progress_before_it_keeps_the_log() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let change = store.writer().unwrap();
        std::thread::scope(|s| {
            let reported = s.spawn(|| store.watch(Err::<(), _>(image_sync_error())));
            std::thread::sleep(Duration::from_millis(100));
            assert_eq!(
                store.failed.load(Ordering::Acquire),
                0,
                "the store stopped during a change"
            );
            assert!(
                !kept_log(&store.path).exists(),
                "the log was kept during a change"
            );
            drop(change);
            assert!(reported.join().unwrap().is_err());
        });
        assert_ne!(
            store.failed.load(Ordering::Acquire),
            0,
            "the store did not stop"
        );
        assert!(kept_log(&store.path).exists(), "the log was not kept");
    }

    /// On a file system without hard links the log is copied, and the copy is whole: the
    /// partial name is gone, and recovering from the pair holds the confirmed commit.
    #[test]
    fn a_log_without_hard_links_is_copied_whole_and_recovers_the_confirmed_commit() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        drop(reader);
        fail_image_sync(&store, on_disk);
        lock(&FAIL_NEXT_LINK).push(kept_log(&store.path));
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        drop(store);
        assert!(
            !partial_log(&path).exists(),
            "a finished copy left its partial name"
        );
        refused_with_kept_log(&path);
        let (_copies, copy) = copy_of_the_pair(&path);
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&recovered),
            "the copied log does not hold the confirmed data of a"
        );
    }

    /// A copy of the log that is interrupted leaves its partial name behind, and the image
    /// stays refused: the log is still beside the image, and a copy of that log holds the
    /// confirmed commit. Nothing removes the partial copy, so it cannot open the image again.
    #[test]
    fn an_interrupted_copy_of_the_log_keeps_the_image_refused_and_the_log_beside_it() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        fail_image_sync(&store, on_disk);
        lock(&FAIL_NEXT_LINK).push(kept_log(&store.path));
        lock(&FAIL_NEXT_COPY).push(kept_log(&store.path));
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        drop(store);
        assert!(
            !kept_log(&path).exists(),
            "an interrupted copy made the kept name"
        );
        assert!(
            partial_log(&path).exists(),
            "an interrupted copy left no partial name"
        );
        match Store::open(&path, Options::default()) {
            Ok(_) => panic!("an image with an interrupted copy opened"),
            Err(Error::Image(msg)) => assert!(msg.contains(PARTIAL_LOG), "{msg}"),
            Err(e) => panic!("the refusal is not an image error: {e}"),
        }
        let copies = tempfile::tempdir().unwrap();
        let copy = copies.path().join("image");
        std::fs::copy(&path, &copy).unwrap();
        std::fs::copy(
            format!("{}-wal", path.display()),
            format!("{}-wal", copy.display()),
        )
        .unwrap();
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&recovered),
            "the log beside the image does not hold the confirmed data of a"
        );
        drop(reader);
    }

    /// A failed flush of the log keeps the log under its second name, and the close that follows
    /// must not fold the log into the image and delete it: the store does not trust what the
    /// failed flush left in the log, and the log is what is left to recover from.
    #[test]
    fn a_failed_flush_of_the_log_is_kept_and_not_folded_by_the_last_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        let target = {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
            lock(&store.dirty).commits
        };
        store.fail_next_flush(|| {});
        assert!(
            store.flush(target, None).is_err(),
            "the flush the disk refused"
        );
        assert!(
            store.close().is_err(),
            "a close after a failed flush must fail"
        );
        let kept = kept_log(&store.path);
        drop(store);
        let wal = beside(&path.canonicalize().unwrap(), "-wal");
        assert!(
            wal.metadata().is_ok_and(|m| m.len() > 0),
            "the last close deleted the log of a failed flush"
        );
        assert!(kept.exists(), "a failed flush kept no name for the log");
    }

    /// A1: a flush of the log fails after an earlier flush succeeded. The next start is refused,
    /// and the refusal says how to recover. The kept log holds the commit the earlier flush
    /// confirmed, and a copy of the pair has it: following the refusal loses nothing confirmed.
    #[test]
    fn a_start_after_a_failed_flush_of_the_log_is_refused_and_keeps_the_confirmed_commit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"a", &new).unwrap();
        store.sync().unwrap();
        store.create(ROOT, b"b", &new).unwrap();
        store.fail_next_flush(|| {});
        assert!(store.sync().is_err(), "the flush the disk refused");
        assert!(
            store.close().is_err(),
            "a close after a failed flush must fail"
        );
        drop(store);
        match Store::open(&path, Options::default()) {
            Ok(_) => panic!("an image whose flush of the log failed opened"),
            Err(Error::Image(msg)) => {
                assert!(msg.contains(KEPT_LOG), "{msg}");
                assert!(msg.contains("docs/troubleshooting.md"), "{msg}");
            }
            Err(e) => panic!("the refusal is not an image error: {e}"),
        }
        let (_copies, copy) = copy_of_the_pair(&path);
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            recovered.lookup(ROOT, b"a").unwrap().is_some(),
            "the kept log does not hold the commit that a flush confirmed"
        );
    }

    /// A failed flush whose log cannot be kept: the hard link is refused and the copy is
    /// interrupted, so only the partial name is left. The last close must not fold and delete
    /// the log beside the image, which is then the only whole copy of it, and the partial name
    /// refuses the image.
    #[test]
    fn a_failed_flush_whose_log_cannot_be_kept_is_not_deleted_by_the_last_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        let target = {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
            lock(&store.dirty).commits
        };
        lock(&FAIL_NEXT_LINK).push(kept_log(&store.path));
        lock(&FAIL_NEXT_COPY).push(kept_log(&store.path));
        store.fail_next_flush(|| {});
        assert!(
            store.flush(target, None).is_err(),
            "the flush the disk refused"
        );
        assert!(
            store.close().is_err(),
            "a close after a failed flush must fail"
        );
        let (kept, partial) = (kept_log(&store.path), partial_log(&store.path));
        drop(store);
        assert!(!kept.exists(), "an interrupted copy made the kept name");
        assert!(partial.exists(), "an interrupted copy left no partial name");
        assert!(
            beside(&path.canonicalize().unwrap(), "-wal")
                .metadata()
                .is_ok_and(|m| m.len() > 0),
            "the last close deleted the log that no whole copy of it holds"
        );
        match Store::open(&path, Options::default()) {
            Ok(_) => panic!("an image with an interrupted copy opened"),
            Err(Error::Image(msg)) => assert!(msg.contains(PARTIAL_LOG), "{msg}"),
            Err(e) => panic!("the refusal is not an image error: {e}"),
        }
    }

    /// A failed sync of the image whose log cannot be kept: the hard link is refused, and the
    /// copy is interrupted, so only the partial name is left. Nothing is kept under the second
    /// name, and the last close must not fold and delete the log: the log beside the image is
    /// then the only whole copy of the confirmed commits, and the partial name refuses the image.
    #[test]
    fn a_failed_image_sync_whose_log_cannot_be_kept_is_not_deleted_by_the_last_close() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        drop(reader);
        fail_image_sync(&store, on_disk);
        lock(&FAIL_NEXT_LINK).push(kept_log(&path));
        lock(&FAIL_NEXT_COPY).push(kept_log(&path));
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        drop(store);
        assert!(
            !kept_log(&path).exists(),
            "an interrupted copy made the kept name"
        );
        assert!(
            partial_log(&path).exists(),
            "an interrupted copy left no partial name"
        );
        assert!(
            beside(&path, "-wal").metadata().is_ok_and(|m| m.len() > 0),
            "the last close deleted the log that no whole copy of it holds"
        );
        let copies = tempfile::tempdir().unwrap();
        let copy = copies.path().join("image");
        std::fs::copy(&path, &copy).unwrap();
        std::fs::copy(beside(&path, "-wal"), format!("{}-wal", copy.display())).unwrap();
        let recovered = Store::open(&copy, Options::default()).unwrap();
        assert!(
            holds_data_of_a(&recovered),
            "the log beside the image does not hold the confirmed data of a"
        );
    }

    /// The kept name is made, but the sync of its directory fails after the name was made, so
    /// the name may not survive a power cut. The log beside the image is then not deleted by
    /// the last close either, and the image is refused while the kept name exists.
    #[test]
    fn a_failed_directory_sync_after_the_kept_name_keeps_the_log_beside_the_image() {
        let (_dir, path, store, reader, on_disk) = partly_copied_image();
        drop(reader);
        fail_image_sync(&store, on_disk);
        lock(&FAIL_NEXT_DIR_SYNC).push(store.path.clone());
        assert!(
            checkpoint(&store).is_err(),
            "the sync of the image must fail"
        );
        assert!(store.close().is_err(), "a stop after a failure must fail");
        drop(store);
        assert!(kept_log(&path).exists(), "the kept name was not made");
        assert!(
            beside(&path, "-wal").metadata().is_ok_and(|m| m.len() > 0),
            "the last close deleted the log while the kept name may not be durable"
        );
        refused_with_kept_log(&path);
    }

    /// Two reads wait for the only connection, and the store then stops through a
    /// failed sync, which wakes nobody. The connection comes back: each waiter must
    /// be refused. A waiter that is refused takes no connection, so it must wake the
    /// others itself, or they sleep for ever.
    #[test]
    fn every_read_waiting_for_a_connection_is_refused_by_a_stop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let options = Options {
            readers: 1,
            ..Options::default()
        };
        let store = Store::open(&path, options).unwrap();
        let (inside, entered) = std::sync::mpsc::channel();
        let (leave, released) = std::sync::mpsc::channel::<()>();
        let released = Mutex::new(released);
        let (answered, refused) = std::sync::mpsc::channel();
        std::thread::scope(|s| {
            let holder = s.spawn(|| {
                store.read(|conn| {
                    conn.query_row("select count(*) from inode", [], |_| Ok(()))?;
                    inside.send(()).unwrap();
                    lock(&released).recv().unwrap();
                    Ok(())
                })
            });
            entered.recv_timeout(Duration::from_secs(10)).unwrap();
            let shared = &store;
            let waiters: Vec<_> = (0..2)
                .map(|_| {
                    let answers = &answered;
                    s.spawn(move || answers.send(shared.read(|_| Ok(())).is_err()).unwrap())
                })
                .collect();
            std::thread::sleep(Duration::from_millis(100));
            let new = New {
                mode: libc::S_IFREG | 0o644,
                ..New::default()
            };
            store.create(ROOT, b"f", &new).unwrap();
            // The flush of this sync fails, and the failure stops the store.
            store.fail_next_flush(|| {});
            assert!(store.sync().is_err(), "the hooked sync fails");
            leave.send(()).unwrap();
            let results: Vec<_> = (0..2)
                .map(|_| refused.recv_timeout(Duration::from_secs(10)))
                .collect();
            // Only now, so that a waiter left asleep cannot hang the scope.
            store.wake_readers();
            holder.join().unwrap().unwrap();
            for waiter in waiters {
                waiter.join().unwrap();
            }
            assert!(
                results.iter().all(|r| matches!(r, Ok(true))),
                "a read waiting for a connection was not refused by the stop: {results:?}"
            );
        });
    }

    /// Through a symbolic link, a flush must sync the log that SQLite writes: it
    /// follows the link and keeps `<image>-wal` beside the image, not beside the
    /// link. Syncing another file acknowledges commits that a power cut loses.
    #[test]
    fn a_flush_through_a_symbolic_link_syncs_the_log_sqlite_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (real, links) = (dir.path().join("real"), dir.path().join("links"));
        std::fs::create_dir_all(&real).unwrap();
        std::fs::create_dir_all(&links).unwrap();
        let image = real.join("image");
        let link = links.join("image");
        create(&image, 0o755, 0, 0).unwrap();
        std::os::unix::fs::symlink(&image, &link).unwrap();
        let store = Store::open(&link, Options::default()).unwrap();
        let new = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"f", &new).unwrap();
        let target = {
            let mut w = store.writer().unwrap();
            store.commit(&mut w).unwrap();
            lock(&store.dirty).commits
        };
        // The hook records the file behind the descriptor that the flush syncs.
        let synced = Arc::new(Mutex::new(None));
        let (seen, fd) = (synced.clone(), store.wal.as_raw_fd());
        let record = move || {
            *lock(&seen) = std::fs::read_link(format!("/proc/self/fd/{fd}")).ok();
        };
        lock(&FAIL_NEXT_SYNC).push((fd, Box::new(record)));
        assert!(store.flush(target, None).is_err(), "the hooked sync fails");
        let log = PathBuf::from(format!("{}-wal", image.canonicalize().unwrap().display()));
        assert_eq!(
            lock(&synced).take(),
            Some(log),
            "the flush synced a file other than the log SQLite writes"
        );
    }

    /// A link is another name for the image, not another image: an open through
    /// it finds the image in use, as an open through the image itself does.
    #[test]
    fn a_symbolic_link_to_an_open_image_finds_it_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let image = dir.path().join("image");
        let link = dir.path().join("link");
        create(&image, 0o755, 0, 0).unwrap();
        std::os::unix::fs::symlink(&image, &link).unwrap();
        let store = Store::open(&image, Options::default()).unwrap();
        match Store::open(&link, Options::default()) {
            Err(Error::Image(msg)) => assert!(msg.contains("already in use"), "{msg}"),
            other => panic!("a second open through a link returned {:?}", other.err()),
        }
        store.close().unwrap();
    }

    /// The first background thread starts, the second cannot. The open fails, and
    /// the image must be free at once: the thread that did start must not keep the
    /// store, and with it the lock, alive until the process exits.
    #[test]
    fn a_failed_open_leaves_the_image_free() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        *lock(&FAIL_NEXT_SPAWN) = Some((path.clone(), "flocon-wal"));
        assert!(
            Store::open(&path, Options::default()).is_err(),
            "the second thread could not start, so the open fails"
        );
        let store = Store::open(&path, Options::default())
            .expect("a failed open leaves no lock on the image");
        store.close().unwrap();
    }

    /// The sync of the log that a start makes fails. The open fails, and the log is kept under
    /// its second name: the kernel may have dropped pages of it that this sync could not write,
    /// so the next start must be refused rather than append after them. The store that the open
    /// drops must not let its last connection fold the log into the image and delete it.
    #[test]
    fn a_start_whose_log_sync_fails_keeps_the_log_and_refuses_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let canonical = path.canonicalize().unwrap();
        lock(&FAIL_NEXT_OPEN_SYNC).push(canonical.clone());
        assert!(
            Store::open(&path, Options::default()).is_err(),
            "the sync of the log failed, so the start fails"
        );
        assert!(
            beside(&canonical, "-wal").exists(),
            "the last connection of a failed start deleted the log"
        );
        assert!(
            kept_log(&canonical).exists(),
            "a failed start kept no name for the log"
        );
        refused_with_kept_log(&canonical);
    }

    /// A batch of an erasure takes its bytes out of the allocation that readers see,
    /// once the batch is committed: the file is not erased in one batch, and each
    /// read after a batch gives what is left.
    #[test]
    fn an_erasure_batch_changes_the_allocation_that_readers_see() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        store.join_threads();
        let file = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = store.create(ROOT, b"f", &file).unwrap().ino;
        store.hold(ino);
        // 64 full blocks, and one batch of the erasure takes at most ERASE_BYTES of them.
        let size = 64 * BLOCK_SIZE as u64;
        store
            .write_file(ino, 0, &vec![7; size as usize], false)
            .unwrap();
        store.sync().unwrap();
        store.unlink(ROOT, b"f").unwrap();
        store.sync().unwrap();
        // A committed read of the allocation.
        assert_eq!(store.getattr(ino).unwrap().alloc, size);
        assert!(!store.erase_some(ino).unwrap(), "erased in one batch");
        store.sync().unwrap();
        assert_eq!(
            store.getattr(ino).unwrap().alloc,
            size - data::ERASE_BYTES as u64
        );
        store.release([(ino, 1)]);
    }

    /// A batch of an erasure takes at most 128 blocks, however small they are: the rest
    /// of the file waits for the next batch, and its bytes stay allocated until then.
    #[test]
    fn an_erasure_batch_takes_at_most_128_blocks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        store.join_threads();
        let file = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = store.create(ROOT, b"f", &file).unwrap().ino;
        store.hold(ino);
        // 200 blocks of 1 KiB, each apart from the next: none is merged with another.
        for i in 0..200u64 {
            store.write_file(ino, i * 4096, &[7; 1024], false).unwrap();
        }
        store.sync().unwrap();
        store.unlink(ROOT, b"f").unwrap();
        store.sync().unwrap();
        assert_eq!(store.getattr(ino).unwrap().alloc, 200 * 1024);
        assert!(!store.erase_some(ino).unwrap(), "erased in one batch");
        store.sync().unwrap();
        assert_eq!(store.getattr(ino).unwrap().alloc, (200 - 128) * 1024);
        assert!(store.erase_some(ino).unwrap(), "the rest is not erased");
        assert!(!store.exists(ino).unwrap());
        store.release([(ino, 1)]);
        store.close().unwrap();
    }

    /// The number of an erased file goes to the next file, and a second queue entry
    /// for the erased one would erase that file. `Usage` queues each inode once. The
    /// janitor is stopped here, so that each step is the test's own: a janitor run
    /// in the background would race with the reuse of the number.
    #[test]
    fn a_queued_erasure_does_not_erase_a_number_given_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        store.join_threads();
        let file = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        store.create(ROOT, b"keep", &file).unwrap();
        // The newest file: SQLite gives its number to the next file once it is erased.
        let first = store.create(ROOT, b"first", &file).unwrap().ino;
        store.hold(first);
        store.unlink(ROOT, b"first").unwrap();
        // The kernel restarts twice before anything is erased.
        store.release_all();
        store.release_all();
        let queued = std::mem::take(&mut lock(&store.signals).reap);
        assert_eq!(queued, [first], "an erased file was queued twice");
        let mut given = None;
        for ino in queued {
            while !store.erase_some(ino).unwrap() {}
            given.get_or_insert_with(|| store.create_unnamed(ROOT, &file).unwrap().ino);
        }
        assert_eq!(given, Some(first), "the number was not given again");
        // The second queue entry would have erased the file that has the number now.
        assert!(
            store.exists(first).unwrap(),
            "a queued erasure erased a number given again"
        );
        store.close().unwrap();
    }
}
