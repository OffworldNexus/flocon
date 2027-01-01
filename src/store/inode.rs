//! Inodes: everything about a file except its name and its data.

use std::cell::RefCell;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::error::{Error, Result, refuse};
use super::{Counts, Ino, ROOT, Store, Tx, acl, data, xattr};

/// Times are nanoseconds since 1970.
pub fn now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// What the kernel is told about a file. `ino`, the times, mode, owner, size and
/// rdev are columns of the `inode` row.
///
/// `nlink` and `parent` are not columns: the model keeps the names in `link`, and
/// they are counted from those. [`Inode::load`] counts them, for the replies to the
/// kernel. [`Inode::load_row`] leaves them at zero, and serves the operations that
/// only write the row back. `alloc` is the column `allocated`: the bytes the blocks
/// hold, kept by the triggers of `schema` in the same transaction as the blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub ino: Ino,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    /// Names that lead to the file. A directory counts its `.` and the `..` of
    /// each subdirectory, and an erased-to-be file has none.
    pub nlink: u32,
    /// The directory that names a directory: its own for the root.
    pub parent: Ino,
    pub size: u64,
    /// The bytes its blocks hold.
    pub alloc: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub btime: i64,
}

/// The columns that [`Inode::from_row`] reads, from a table aliased as `i`, with
/// what the model derives: the links and the parent. `ROOT` has no link, and is its
/// own parent. The link count of a directory is 2 when it has a name, and
/// [`Inode::counted`] adds its subdirectories.
macro_rules! columns {
    () => {
        "i.id, i.mode, i.uid, i.gid, i.rdev, \
         (case when i.mode & 61440 = 16384 \
          then (case when i.id = 1 or exists (select 1 from link where child_id = i.id) \
                then 2 else 0 end) \
          else (select count(*) from link where child_id = i.id) end), \
         (case when i.id = 1 then 1 else ifnull((select parent_id from link where child_id = i.id limit 1), 0) end), \
         i.size, i.allocated, \
         i.atime, i.mtime, i.ctime, i.btime"
    };
}
pub(super) use columns;

/// The same columns as `columns!`, for the loads that leave the derived ones at zero.
macro_rules! row {
    () => {
        "i.id, i.mode, i.uid, i.gid, i.rdev, 0, 0, i.size, i.allocated, i.atime, i.mtime, i.ctime, i.btime"
    };
}

/// A negative `allocated` is damage. The triggers of `schema` keep it the sum of the
/// blocks, and nothing else writes it. The error stops the store, which then refuses
/// the change, rather than counting about 2^64 bytes.
fn not_damaged(ino: Ino, allocated: i64) -> Result<()> {
    if allocated < 0 {
        return Err(Error::Image(format!(
            "inode {ino} has {allocated} bytes allocated: the image is damaged"
        )));
    }
    Ok(())
}

impl Inode {
    pub fn from_row(r: &Row<'_>) -> rusqlite::Result<Inode> {
        Ok(Inode {
            ino: r.get::<_, i64>(0)? as u64,
            mode: r.get(1)?,
            uid: r.get(2)?,
            gid: r.get(3)?,
            rdev: r.get(4)?,
            nlink: r.get(5)?,
            parent: r.get::<_, i64>(6)? as u64,
            size: r.get::<_, i64>(7)? as u64,
            alloc: r.get::<_, i64>(8)? as u64,
            atime: r.get(9)?,
            mtime: r.get(10)?,
            ctime: r.get(11)?,
            btime: r.get(12)?,
        })
    }

    /// Loads an inode with `nlink` and `parent` counted. For the replies to the
    /// kernel.
    pub(super) fn load(conn: &Connection, ino: Ino, counts: &Counts<'_>) -> Result<Inode> {
        let found = conn
            .prepare_cached(concat!(
                "select ",
                columns!(),
                " from inode i where i.id = ?"
            ))?
            .query_row([ino as i64], Inode::from_row)
            .optional()?;
        match found {
            Some(inode) => Ok(inode.counted(counts)),
            None => refuse(libc::ENOENT),
        }
    }

    /// Fills in what the model derives from the rows: the link count of a directory
    /// that has a name, which is 2 plus its subdirectories, see `Dirty::subdirs`.
    pub(super) fn counted(mut self, counts: &Counts<'_>) -> Inode {
        if self.is_dir() && self.nlink != 0 {
            self.nlink += counts.subdirs(self.ino);
        }
        self
    }

    /// Loads an inode as its row. `nlink` and `parent` are zero: nothing that
    /// replies to the kernel may use it.
    pub fn load_row(conn: &Connection, ino: Ino) -> Result<Inode> {
        let found = conn
            .prepare_cached(concat!("select ", row!(), " from inode i where i.id = ?"))?
            .query_row([ino as i64], Inode::from_row)
            .optional()?;
        match found {
            Some(inode) => Ok(inode),
            None => refuse(libc::ENOENT),
        }
    }

    /// Loads a directory as its row, or refuses with `ENOTDIR`.
    pub fn load_dir(conn: &Connection, ino: Ino) -> Result<Inode> {
        let inode = Inode::load_row(conn, ino)?;
        if inode.is_dir() {
            Ok(inode)
        } else {
            refuse(libc::ENOTDIR)
        }
    }

    /// Writes a new inode, under the number SQLite gives its row: the number after
    /// the highest one in use, or the number of the newest file erased once that
    /// one was the newest. The number is returned.
    pub(super) fn insert(&self, tx: &Tx<'_>) -> Result<Ino> {
        debug_assert_eq!(self.ino, 0);
        let ino = self.insert_row(tx.conn)?;
        tx.store
            .files
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tx.touch(ino);
        Ok(ino)
    }

    /// Writes the row. With `ino` 0, SQLite gives it a number.
    pub fn insert_row(&self, conn: &Connection) -> Result<Ino> {
        conn.prepare_cached(
            "insert into inode (id, mode, uid, gid, rdev, size, atime, mtime, ctime, btime) \
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![
            (self.ino != 0).then_some(self.ino as i64),
            self.mode,
            self.uid,
            self.gid,
            self.rdev,
            self.size as i64,
            self.atime,
            self.mtime,
            self.ctime,
            self.btime,
        ])?;
        Ok(conn.last_insert_rowid() as u64)
    }

    /// Writes the row back, and hides it from the readers until the commit.
    ///
    /// The mode is its own statement, and it names the mode only of a row whose mode
    /// differs. A statement that sets `mode` rewrites the index `idx_inode_mode` even
    /// when the value is the same, and most saves keep the mode: an upper bound of 15%
    /// fewer storage bytes per write-and-flush operation (#124). Comparing with the
    /// stored value, rather than tracking which paths changed the mode, means a change
    /// cannot be lost: whatever a path left in `self.mode` is what ends up stored.
    pub(super) fn save(&self, tx: &Tx<'_>) -> Result<()> {
        tx.touch(self.ino);
        tx.conn
            .prepare_cached(
                "update inode set uid = ?, gid = ?, size = ?, \
                 atime = ?, mtime = ?, ctime = ? where id = ?",
            )?
            .execute(params![
                self.uid,
                self.gid,
                self.size as i64,
                self.atime,
                self.mtime,
                self.ctime,
                self.ino as i64,
            ])?;
        tx.conn
            .prepare_cached("update inode set mode = ? where id = ? and mode <> ?")?
            .execute(params![self.mode, self.ino as i64, self.mode])?;
        Ok(())
    }

    /// Refuses a change of the blocks of `ino` that leaves its `allocated` negative. Called
    /// after the change, in its transaction, so that the change is not committed.
    pub(super) fn ensure_allocated_after(conn: &Connection, ino: Ino) -> Result<()> {
        let allocated: i64 = conn
            .prepare_cached("select allocated from inode where id = ?")?
            .query_row([ino as i64], |r| r.get(0))?;
        not_damaged(ino, allocated)
    }

    /// Refuses a change of the blocks or the size of a file whose `allocated` is negative,
    /// see `not_damaged`. Only those changes are refused: a name, a link or an erasure of
    /// the file must still work, so that a damaged file can be removed. The check is made
    /// before the change, so that the change cannot make the count positive and hide the
    /// damage.
    pub(super) fn ensure_not_damaged(&self) -> Result<()> {
        not_damaged(self.ino, self.alloc as i64)
    }

    /// The file type bits must be compared as a whole: a socket and a block
    /// device both contain the bit of a directory.
    pub fn kind(&self) -> u32 {
        self.mode & libc::S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.kind() == libc::S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.kind() == libc::S_IFREG
    }

    /// Drops what gives the file's owner's powers to whoever runs it, because
    /// its content or its owner changes. `suid` is false when the caller may
    /// keep the setuid and setgid bits.
    pub fn drop_privileges(&mut self, conn: &Connection, suid: bool) -> Result<()> {
        if self.is_dir() {
            return Ok(());
        }
        if suid {
            self.mode &= !libc::S_ISUID;
            // Without group execution, setgid means mandatory locking.
            if self.mode & libc::S_IXGRP != 0 {
                self.mode &= !libc::S_ISGID;
            }
        }
        xattr::delete(conn, self.ino, xattr::CAPS)?;
        Ok(())
    }
}

/// Whether a name still leads to `ino`, or it is the root. Without one, the file
/// is erased once nobody uses it.
pub(super) fn linked(conn: &Connection, ino: Ino) -> Result<bool> {
    if ino == ROOT {
        return Ok(true);
    }
    Ok(conn
        .prepare_cached("select exists (select 1 from link where child_id = ?)")?
        .query_row([ino as i64], |r| r.get(0))?)
}

/// Whether a directory holds names. One that does is never erased: its names
/// would go with it, and then the names of the files in it.
pub(super) fn has_entries(conn: &Connection, dir: Ino) -> Result<bool> {
    Ok(conn
        .prepare_cached("select exists (select 1 from link where parent_id = ?)")?
        .query_row([dir as i64], |r| r.get(0))?)
}

/// The directory that names `dir`. The root is its own. A directory without a
/// name is its own too: nothing names it any more.
pub(super) fn parent_of(conn: &Connection, dir: Ino) -> Result<Ino> {
    if dir == ROOT {
        return Ok(ROOT);
    }
    let parent: Option<i64> = conn
        .prepare_cached("select parent_id from link where child_id = ? limit 1")?
        .query_row([dir as i64], |r| r.get(0))
        .optional()?;
    Ok(parent.map_or(dir, |p| p as u64))
}

/// Which attributes to change, and to what.
#[derive(Clone, Copy, Debug, Default)]
pub struct Changes {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    pub atime: Option<i64>,
    pub mtime: Option<i64>,
    pub ctime: Option<i64>,
    /// The caller has no right to keep the setuid and setgid bits.
    pub drop_suid: bool,
}

impl Store {
    pub fn getattr(&self, ino: Ino) -> Result<Inode> {
        self.view_with(
            ino,
            |conn, counts| Inode::load(conn, ino, counts),
            |_, _| {},
        )
    }

    /// Applies the changes of one `chmod`, `chown`, `truncate` or `utimens`.
    pub fn setattr(&self, ino: Ino, c: &Changes) -> Result<Inode> {
        // A truncation cuts the block that holds the new end, and rewrites what is left
        // of it: that needs room, as a write does. The blocks it removes whole need none.
        let plan = RefCell::new(None);
        self.mutate_with(
            |conn| match c.size {
                Some(size) => {
                    let made = data::plan_resize(conn, ino, size)?;
                    let reserve = made.reserve();
                    *plan.borrow_mut() = Some(made);
                    Ok(reserve)
                }
                None => Ok(0),
            },
            |tx: &Tx<'_>| {
                let mut inode = Inode::load_row(tx.conn, ino)?;
                let now = now();
                if let Some(size) = c.size {
                    if inode.is_dir() {
                        return refuse(libc::EISDIR);
                    }
                    if !inode.is_file() {
                        return refuse(libc::EINVAL);
                    }
                    inode.ensure_not_damaged()?;
                    let Some(made) = plan.take() else {
                        return refuse(libc::EIO);
                    };
                    data::resize(tx.conn, &mut inode, made, size)?;
                    Inode::ensure_allocated_after(tx.conn, ino)?;
                    inode.mtime = now;
                }
                if c.uid.is_some() || c.gid.is_some() || c.size.is_some() {
                    let owner = c.uid.is_some() || c.gid.is_some();
                    inode.drop_privileges(tx.conn, owner || c.drop_suid)?;
                }
                inode.uid = c.uid.unwrap_or(inode.uid);
                inode.gid = c.gid.unwrap_or(inode.gid);
                if let Some(mode) = c.mode {
                    inode.mode = inode.kind() | (mode & 0o7777);
                    if let Some(raw) = xattr::load(tx.conn, ino, acl::ACCESS)? {
                        let acl = acl::Acl::parse(&raw)?.with_mode(inode.mode);
                        xattr::store(tx.conn, ino, acl::ACCESS, &acl.to_bytes())?;
                    }
                }
                inode.atime = c.atime.unwrap_or(inode.atime);
                inode.mtime = c.mtime.unwrap_or(inode.mtime);
                inode.ctime = c.ctime.unwrap_or(now);
                inode.save(tx)?;
                Inode::load(tx.conn, ino, &tx.counts())
            },
        )
    }
}
