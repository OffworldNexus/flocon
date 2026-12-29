//! Inodes: everything about a file except its name and its data.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::error::{Result, refuse};
use super::{Ino, ROOT, Store, Tx, acl, data, xattr};

/// The file may have extended attributes. Kernels ask for some of them on every
/// access, and this answers without a query for the many files without any.
pub const HAS_XATTR: u32 = 1;
/// The file has an access ACL, which must follow changes of the mode.
pub const HAS_ACCESS_ACL: u32 = 2;
/// The directory has a default ACL, which new files inherit.
pub const HAS_DEFAULT_ACL: u32 = 4;
/// The file has capabilities (`security.capability`), lost when it is modified.
pub const HAS_CAPS: u32 = 8;

/// Times are nanoseconds since 1970.
pub fn now() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

/// What the kernel is told about a file. `ino` and the times, mode, owner, size
/// and flags are columns of the `inode` row.
///
/// `nlink`, `parent` and `alloc` are not columns: the model keeps the names in
/// `link` and the data in `block`, and they are counted from those. [`Inode::load`]
/// counts them, for the replies to the kernel. [`Inode::load_row`] leaves them at
/// zero, and serves the operations that only write the row back.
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
    pub flags: u32,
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
/// what the model derives: the links, the parent and the bytes of the blocks.
/// `ROOT` has no link, and is its own parent.
macro_rules! columns {
    () => {
        "i.id, i.mode, i.uid, i.gid, i.rdev, \
         (case when i.mode & 61440 = 16384 \
          then (case when i.id = 1 or exists (select 1 from link where child_id = i.id) \
                then 2 + (select count(*) from link l join inode c on c.id = l.child_id \
                          where l.parent_id = i.id and c.mode & 61440 = 16384) \
                else 0 end) \
          else (select count(*) from link where child_id = i.id) end), \
         i.flags, \
         (case when i.id = 1 then 1 else ifnull((select parent_id from link where child_id = i.id limit 1), 0) end), \
         i.size, \
         (select ifnull(sum(length(b.data)), 0) from block b where b.inode_id = i.id), \
         i.atime, i.mtime, i.ctime, i.btime"
    };
}
pub(super) use columns;

/// The same columns as `columns!`, for the loads that leave the derived ones at zero.
macro_rules! row {
    () => {
        "i.id, i.mode, i.uid, i.gid, i.rdev, 0, i.flags, 0, i.size, 0, i.atime, i.mtime, i.ctime, i.btime"
    };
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
            flags: r.get(6)?,
            parent: r.get::<_, i64>(7)? as u64,
            size: r.get::<_, i64>(8)? as u64,
            alloc: r.get::<_, i64>(9)? as u64,
            atime: r.get(10)?,
            mtime: r.get(11)?,
            ctime: r.get(12)?,
            btime: r.get(13)?,
        })
    }

    /// Loads an inode with `nlink`, `parent` and `alloc` counted. For the replies
    /// to the kernel: the count of the bytes of a file reads all its blocks.
    pub fn load(conn: &Connection, ino: Ino) -> Result<Inode> {
        let found = conn
            .prepare_cached(concat!(
                "select ",
                columns!(),
                " from inode i where i.id = ?"
            ))?
            .query_row([ino as i64], Inode::from_row)
            .optional()?;
        match found {
            Some(inode) => Ok(inode),
            None => refuse(libc::ENOENT),
        }
    }

    /// Loads an inode as its row. `nlink`, `parent` and `alloc` are zero: nothing
    /// that replies to the kernel may use it.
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
        tx.touch(ino);
        Ok(ino)
    }

    /// Writes the row. With `ino` 0, SQLite gives it a number.
    pub fn insert_row(&self, conn: &Connection) -> Result<Ino> {
        conn.prepare_cached(
            "insert into inode (id, mode, uid, gid, rdev, flags, size, atime, mtime, ctime, btime) \
             values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )?
        .execute(params![
            (self.ino != 0).then_some(self.ino as i64),
            self.mode,
            self.uid,
            self.gid,
            self.rdev,
            self.flags,
            self.size as i64,
            self.atime,
            self.mtime,
            self.ctime,
            self.btime,
        ])?;
        Ok(conn.last_insert_rowid() as u64)
    }

    /// Writes the row back, and hides it from the readers until the commit.
    pub(super) fn save(&self, tx: &Tx<'_>) -> Result<()> {
        tx.touch(self.ino);
        tx.conn
            .prepare_cached(
                "update inode set mode = ?, uid = ?, gid = ?, flags = ?, size = ?, \
                 atime = ?, mtime = ?, ctime = ? where id = ?",
            )?
            .execute(params![
                self.mode,
                self.uid,
                self.gid,
                self.flags,
                self.size as i64,
                self.atime,
                self.mtime,
                self.ctime,
                self.ino as i64,
            ])?;
        Ok(())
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
        if self.flags & HAS_CAPS != 0 {
            xattr::delete(conn, self, xattr::CAPS)?;
        }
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
        self.view(ino, |conn| Inode::load(conn, ino))
    }

    /// Applies the changes of one `chmod`, `chown`, `truncate` or `utimens`.
    pub fn setattr(&self, ino: Ino, c: &Changes) -> Result<Inode> {
        self.mutate(0, |tx: &Tx<'_>| {
            let mut inode = Inode::load_row(tx.conn, ino)?;
            let now = now();
            if let Some(size) = c.size {
                if inode.is_dir() {
                    return refuse(libc::EISDIR);
                }
                if !inode.is_file() {
                    return refuse(libc::EINVAL);
                }
                data::resize(tx.conn, &mut inode, size)?;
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
                if inode.flags & HAS_ACCESS_ACL != 0
                    && let Some(raw) = xattr::load(tx.conn, ino, acl::ACCESS)?
                {
                    let acl = acl::Acl::parse(&raw)?.with_mode(inode.mode);
                    xattr::store(tx.conn, &mut inode, acl::ACCESS, &acl.to_bytes())?;
                }
            }
            inode.atime = c.atime.unwrap_or(inode.atime);
            inode.mtime = c.mtime.unwrap_or(inode.mtime);
            inode.ctime = c.ctime.unwrap_or(now);
            inode.save(tx)?;
            Inode::load(tx.conn, ino)
        })
    }
}
