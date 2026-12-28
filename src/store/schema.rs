//! The on-disk format, and how connections to it are configured.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags, params};

use super::error::{Error, Result, cannot_open};
use super::inode::{Inode, now};
use super::{CHUNK, ROOT, vfs};

/// "FLCN", in the SQLite header, so that `file` and others can tell an image
/// from any other database.
const APPLICATION_ID: i64 = 0x464c_434e;
/// Bumped whenever an older Flocon could misread the image.
const FORMAT: i64 = 2;
pub const PAGE_SIZE: i64 = 4096;

/// - `inode.parent` is only meaningful for directories, which have one.
/// - `inode.nlink = 0` marks a file that was deleted while in use. It is erased
///   once nobody uses it any more, or at the next opening after a crash.
/// - `inode.alloc` is the sum of the lengths of its chunks.
/// - `dirent.id` doubles as the position of the entry in a directory listing.
/// - `chunk.id` is `inode << 31 | index`. The chunks of a file are therefore
///   next to each other and need no index. A missing chunk is a hole, a chunk
///   shorter than `CHUNK` continues with zeros, and nothing but zeros may lie
///   past the end of the file.
const SCHEMA: &str = "
create table meta (key text primary key, value) without rowid;
create table inode (
    id integer primary key,
    mode integer not null,
    uid integer not null,
    gid integer not null,
    rdev integer not null,
    nlink integer not null,
    flags integer not null,
    parent integer not null,
    size integer not null,
    alloc integer not null,
    atime integer not null,
    mtime integer not null,
    ctime integer not null,
    btime integer not null
);
create index inode_orphan on inode (id) where nlink = 0;
create table dirent (
    id integer primary key,
    parent integer not null,
    name blob not null,
    child integer not null
);
create unique index dirent_name on dirent (parent, name);
create index dirent_list on dirent (parent);
create table chunk (id integer primary key, data blob not null);
create table xattr (
    inode integer not null,
    name blob not null,
    value blob not null,
    primary key (inode, name)
) without rowid;
";

/// Settings of every connection. `synchronous = NORMAL` keeps the database
/// consistent through a power cut; the store itself makes commits durable, see
/// `Store::sync`. Memory mapping stays off: it would make the whole image count
/// as the memory of this process.
fn configure(conn: &Connection, cache_kib: usize) -> Result<()> {
    conn.execute_batch(&format!(
        "pragma synchronous = normal;
         pragma foreign_keys = off;
         pragma temp_store = memory;
         pragma mmap_size = 0;
         pragma cache_size = -{cache_kib};
         pragma wal_autocheckpoint = 0;"
    ))?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    conn.set_prepared_statement_cache_capacity(64);
    Ok(())
}

/// Creates an image, whose root directory gets this mode and owner.
pub fn create(path: &Path, mode: u32, uid: u32, gid: u32) -> Result<()> {
    if path.metadata().is_ok_and(|m| m.len() > 0) {
        return Err(Error::Image(format!("{} already exists", path.display())));
    }
    let mut conn = Connection::open(path)?;
    // Order matters: neither the page size nor auto_vacuum can change once the
    // first table exists, nor the page size once in WAL mode.
    conn.execute_batch(&format!(
        "pragma page_size = {PAGE_SIZE};
         pragma auto_vacuum = incremental;
         pragma journal_mode = wal;"
    ))?;
    configure(&conn, 2048)?;
    let tx = conn.transaction()?;
    tx.execute_batch(SCHEMA)?;
    tx.execute("insert into meta values ('chunk_size', ?)", [CHUNK as i64])?;
    let now = now();
    Inode {
        ino: ROOT,
        mode: libc::S_IFDIR | (mode & 0o7777),
        uid,
        gid,
        rdev: 0,
        nlink: 2,
        flags: 0,
        parent: ROOT,
        size: 0,
        alloc: 0,
        atime: now,
        mtime: now,
        ctime: now,
        btime: now,
    }
    .insert_row(&tx)?;
    tx.pragma_update(None, "application_id", APPLICATION_ID)?;
    tx.pragma_update(None, "user_version", FORMAT)?;
    tx.commit()?;
    conn.execute_batch("pragma synchronous = full; pragma wal_checkpoint(truncate);")?;
    Ok(())
}

/// Opens a connection to an image, after checking that it is one.
pub fn open(path: &Path, cache_kib: usize) -> Result<Connection> {
    // SQLite opens a write-protected `-wal` or `-shm` read-only, without an
    // error: the mount starts, and its first write fails with "attempt to write
    // a readonly database". `check` leaves both write-protected beside a
    // write-protected image, so the refusal names them before the mount starts.
    // SQLite keeps them beside the file a symbolic link points to, not beside
    // the link.
    let real = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    for side in ["-wal", "-shm"] {
        let file = beside(&real, side);
        if file.exists() && !writable(&file) {
            return Err(Error::Image(format!(
                "{} is write-protected: make it writable as well (see the troubleshooting guide)",
                file.display()
            )));
        }
    }
    open_with(path, OpenFlags::SQLITE_OPEN_READ_WRITE, cache_kib)
}

/// Opens an image to look at it. Nothing is written to the image or to an
/// existing `-wal`: a read-write connection copies the `-wal` into the image
/// when it closes, which is what a diagnosis must not do. The `-wal` is still
/// read, so changes not yet copied are seen.
pub fn open_read_only(path: &Path, cache_kib: usize) -> Result<Connection> {
    open_with(path, OpenFlags::SQLITE_OPEN_READ_ONLY, cache_kib)
}

/// Why SQLite could not read the file. A failure of the system is named with its
/// SQLite message, and the image may be fine. When a `-wal` or `-shm` is missing
/// beside an image in a directory that cannot be written, SQLite cannot create
/// it, and that is said too. Any other code is reported as "not a Flocon image":
/// that is what a file that is not a database, or is damaged, gives; a full or
/// busy disk may also end there, and the message then hides the cause.
fn unreadable(path: &Path, e: rusqlite::Error) -> Error {
    match e.sqlite_error_code() {
        Some(
            ErrorCode::CannotOpen
            | ErrorCode::ReadOnly
            | ErrorCode::PermissionDenied
            | ErrorCode::SystemIoFailure,
        ) => {
            let missing = ["-wal", "-shm"]
                .into_iter()
                .any(|side| !beside(path, side).exists());
            if missing && !directory_writable(path) {
                cannot_open(
                    path,
                    format!(
                        "{e}: its directory is not writable, and SQLite must create the -wal and -shm files beside the image"
                    ),
                )
            } else {
                cannot_open(path, e)
            }
        }
        _ => Error::Image(format!("{} is not a Flocon image", path.display())),
    }
}

/// The `-wal` or `-shm` file that SQLite keeps beside an image.
fn beside(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn directory_writable(path: &Path) -> bool {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    writable(dir)
}

/// Whether this process may write to the file or directory.
fn writable(path: &Path) -> bool {
    let Ok(path) = CString::new(path.as_os_str().as_bytes()) else {
        return true;
    };
    // SAFETY: `path` is a valid, NUL-terminated path for the duration of the call.
    unsafe { libc::access(path.as_ptr(), libc::W_OK) == 0 }
}

fn open_with(path: &Path, access: OpenFlags, cache_kib: usize) -> Result<Connection> {
    let flags = access | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    vfs::register();
    let conn = Connection::open_with_flags_and_vfs(path, flags, vfs::NAME)
        .map_err(|e| unreadable(path, e))?;
    let pragma = |name: &str| conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0));
    let id = pragma("application_id").map_err(|e| unreadable(path, e))?;
    let format = pragma("user_version").map_err(|e| unreadable(path, e))?;
    if id != APPLICATION_ID {
        let old: bool = conn.query_row(
            "select count(*) = 3 from sqlite_schema where type = 'table' and name in ('inode', 'link', 'block')",
            [],
            |r| r.get(0),
        )?;
        return Err(if old {
            Error::Image(format!(
                "{} was made by Flocon 0.1, whose format is no longer supported: mount it with that version and copy the files to a new image",
                path.display()
            ))
        } else {
            Error::Image(format!("{} is not a Flocon image", path.display()))
        });
    }
    if format != FORMAT {
        return Err(Error::Image(format!(
            "{} has format {format}, this version of Flocon reads format {FORMAT}",
            path.display()
        )));
    }
    let chunk: i64 = conn.query_row(
        "select value from meta where key = 'chunk_size'",
        params![],
        |r| r.get(0),
    )?;
    if chunk != CHUNK as i64 {
        return Err(Error::Image(format!("unsupported chunk size {chunk}")));
    }
    configure(&conn, cache_kib)?;
    Ok(conn)
}
