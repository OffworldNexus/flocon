//! The on-disk format, and how connections to it are configured.
//!
//! The tables are the owner's model, as it was before the rewrite of the storage
//! engine: `migrations/2025-07-05-000001_create_tables/up.sql` at `9bad63d~1`. Three
//! differences only: the column `inode.allocated`, which holds the bytes the blocks
//! of a file hold, kept by the triggers below; the triggers themselves, which keep
//! the blocks of a file from overlapping; and of the two identical block indexes,
//! `idx_block_range` is the one kept. The engine is built on the model, not the other
//! way round. Images of the previous format are refused.
//!
//! Images may be written with plain SQL, so the rules that the reads rely on are
//! triggers, which every writer meets: no table or column is needed for them.

use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags};

use super::error::{Error, Result, cannot_open};
use super::inode::{Inode, now};
use super::{ROOT, vfs};

/// "FLCN", in the SQLite header, so that `file` and others can tell an image
/// from any other database.
const APPLICATION_ID: i64 = 0x464c_434e;
/// Bumped whenever an older Flocon could misread the image. Images of another
/// format are refused: there is no migration.
const FORMAT: i64 = 5;
pub const PAGE_SIZE: i64 = 4096;

/// The model. Times are nanoseconds since 1970, in `datetime` columns as the model
/// has them. Names are bytes, kept as they are in the `text` columns.
///
/// - `inode.id` is the file's number. A new file takes the row ID SQLite gives it.
/// - A file is erased when no `link` names it any more and nobody uses it. A file
///   removed while in use has no `link` row, and its data stays until then.
/// - `block` rows are the ranges of a file that were written, cut above 1 MiB:
///   `first_byte` and `last_byte` are the range a block covers, and its `data` is
///   exactly that range. A block may be of any length: Flocon cuts its own writes at
///   1 MiB. The blocks of a file never overlap. A `null` `data` is zeros. A range
///   with no block is a hole.
const SCHEMA: &str = "
-- Main inode table to store file/directory metadata
create table inode (
    id integer primary key not null,
    mode integer not null,           -- File type and permissions
    uid integer not null,            -- User ID
    gid integer not null,            -- Group ID
    size integer not null default 0, -- File size in bytes
    allocated integer not null default 0, -- Bytes its blocks hold: sum(length(block.data)), kept by the triggers
    rdev integer not null default 0, -- Raw device ID
    atime datetime not null,         -- Access time
    mtime datetime not null,         -- Modification time
    ctime datetime not null,         -- Change time
    btime datetime not null          -- Birth/creation time
);

-- Directory structure - links between parent and child inodes
create table link (
    parent_id integer not null,
    child_id integer not null,
    name text not null,

    primary key (parent_id, name),
    foreign key (parent_id) references inode(id) on delete cascade,
    foreign key (child_id) references inode(id) on delete cascade
);

-- File data storage in blocks
create table block (
    id integer primary key not null,
    inode_id integer not null,
    first_byte integer not null,    -- Starting byte position (inclusive)
    last_byte integer not null,     -- Ending byte position (inclusive)
    data blob,                      -- Actual data (null for zero-filled blocks)

    foreign key (inode_id) references inode(id) on delete cascade,
    check (first_byte <= last_byte)
);

-- Extended attributes storage
create table xattr (
    inode_id integer not null,
    name text not null,
    value blob not null,

    primary key (inode_id, name),
    foreign key (inode_id) references inode(id) on delete cascade
);

-- Indexes for performance
create index idx_link_child on link(child_id);
create index idx_block_range on block(inode_id, first_byte, last_byte);
create index idx_inode_mode on inode(mode);

-- Blocks of a file never overlap, and start at byte 0 or later, whoever writes them.
-- So the block that covers a byte is the last one that starts at or before it, and
-- a read finds it with one search, whatever the length of the blocks. A new or moved
-- block is compared with its two neighbours: with no two others overlapping, those
-- are the only blocks it can overlap. Each trigger costs two searches of the index.
create trigger block_range_insert after insert on block
when new.first_byte < 0
  or coalesce((select last_byte from block
               where inode_id = new.inode_id and id != new.id and first_byte <= new.first_byte
               order by first_byte desc limit 1), -1) >= new.first_byte
  or coalesce((select first_byte from block
               where inode_id = new.inode_id and id != new.id and first_byte > new.first_byte
               order by first_byte limit 1), 9223372036854775807) <= new.last_byte
begin
  select raise(abort, 'a block overlaps another block of its file, or starts before byte 0');
end;

create trigger block_range_update after update of inode_id, first_byte, last_byte on block
when new.first_byte < 0
  or coalesce((select last_byte from block
               where inode_id = new.inode_id and id != new.id and first_byte <= new.first_byte
               order by first_byte desc limit 1), -1) >= new.first_byte
  or coalesce((select first_byte from block
               where inode_id = new.inode_id and id != new.id and first_byte > new.first_byte
               order by first_byte limit 1), 9223372036854775807) <= new.last_byte
begin
  select raise(abort, 'a block overlaps another block of its file, or starts before byte 0');
end;

-- `inode.allocated` is the sum of the lengths of the blocks of the file. Each change of
-- a block adds or takes away its bytes, in the same transaction. An inode that is
-- inserted gets the sum of the blocks it already has, so the value its writer gave is
-- replaced: blocks may come before their inode when foreign keys are off. No trigger
-- resets it on an update: that would sum the blocks of a file on each change of one.
create trigger block_held_insert after insert on block
begin
  update inode set allocated = allocated + ifnull(length(new.data), 0) where id = new.inode_id;
end;

create trigger block_held_delete after delete on block
begin
  update inode set allocated = allocated - ifnull(length(old.data), 0) where id = old.inode_id;
end;

create trigger block_held_update after update of inode_id, data on block
begin
  update inode set allocated = allocated - ifnull(length(old.data), 0) where id = old.inode_id;
  update inode set allocated = allocated + ifnull(length(new.data), 0) where id = new.inode_id;
end;

create trigger inode_held_insert after insert on inode
begin
  update inode set allocated = (select ifnull(sum(length(data)), 0) from block where inode_id = new.id)
  where id = new.id;
end;
";

/// The triggers of `SCHEMA`. An image without them is not read: its `allocated` and
/// its blocks are kept by no rule, so reads would be wrong. `check` still reads it.
pub(super) const TRIGGERS: [&str; 6] = [
    "block_range_insert",
    "block_range_update",
    "block_held_insert",
    "block_held_delete",
    "block_held_update",
    "inode_held_insert",
];

/// The table that a split of a block passes its tail through, see `data::carve`:
/// blocks never overlap, so a tail cannot be inserted while the block still covers it.
const SPLIT_TABLE: &str = "create temp table if not exists block_split (\
    first_byte integer not null, last_byte integer not null, data blob)";

/// Settings of every connection. `synchronous = NORMAL` keeps the database
/// consistent through a power cut; the store itself makes commits durable, see
/// `Store::sync`. Memory mapping stays off: it would make the whole image count
/// as the memory of this process. Foreign keys are on: the cascading deletes of
/// the model are what erase a file's links, blocks and attributes.
fn configure(conn: &Connection, cache_kib: usize) -> Result<()> {
    conn.execute_batch(&format!(
        "pragma synchronous = normal;
         pragma foreign_keys = on;
         pragma temp_store = memory;
         pragma mmap_size = 0;
         pragma cache_size = -{cache_kib};
         pragma wal_autocheckpoint = 0;"
    ))?;
    conn.execute_batch(SPLIT_TABLE)?;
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
    let now = now();
    Inode {
        ino: ROOT,
        mode: libc::S_IFDIR | (mode & 0o7777),
        uid,
        gid,
        rdev: 0,
        nlink: 2,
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
    let conn = open_with(path, OpenFlags::SQLITE_OPEN_READ_WRITE, cache_kib)?;
    // The rules of the blocks and of `allocated` are triggers. An image without them
    // was made before they existed, and nothing keeps its bytes right: it is not
    // mounted. Format 5 is not bumped for them, and there is no migration.
    let found: i64 = conn.query_row(
        &format!(
            "select count(*) from sqlite_schema where type = 'trigger' and name in ({})",
            TRIGGERS.map(|name| format!("'{name}'")).join(", ")
        ),
        [],
        |r| r.get(0),
    )?;
    if found != TRIGGERS.len() as i64 {
        return Err(Error::Image(format!(
            "{} has no triggers for its blocks, so it was made before they existed: there is no migration, copy the files to a new image",
            path.display()
        )));
    }
    Ok(conn)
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
    configure(&conn, cache_kib)?;
    Ok(conn)
}
