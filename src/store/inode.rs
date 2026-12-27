//! Inodes: everything about a file except its name and its data.

use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::error::{Result, refuse};
use super::{CHUNK_BITS, Ino, MAX_INO, Store, Tx, acl, data, xattr};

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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inode {
    pub ino: Ino,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub nlink: u32,
    pub flags: u32,
    pub parent: Ino,
    pub size: u64,
    pub alloc: u64,
    pub atime: i64,
    pub mtime: i64,
    pub ctime: i64,
    pub btime: i64,
}

/// The columns that [`Inode::from_row`] reads, from a table aliased as `i`.
macro_rules! columns {
    () => {
        "i.id, i.mode, i.uid, i.gid, i.rdev, i.nlink, i.flags, i.parent, \
         i.size, i.alloc, i.atime, i.mtime, i.ctime, i.btime"
    };
}
pub(super) use columns;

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

    /// Loads a directory, or refuses with `ENOTDIR`.
    pub fn load_dir(conn: &Connection, ino: Ino) -> Result<Inode> {
        let inode = Inode::load(conn, ino)?;
        if inode.is_dir() {
            Ok(inode)
        } else {
            refuse(libc::ENOTDIR)
        }
    }

    /// Writes a new inode. With `ino` 0 it gets the number after the highest one in
    /// use, or the lowest free number once that one is past the last chunk id. The
    /// number is returned.
    pub(super) fn insert(&self, tx: &Tx<'_>) -> Result<Ino> {
        debug_assert_eq!(self.ino, 0);
        // This is the hot path of every creation: it stays a single statement.
        let mut ino = self.insert_row(tx.conn)?;
        if ino > MAX_INO {
            // Chunk ids have no room for this number. The row moves to the lowest
            // free one instead. Only when every number is in use is the row removed
            // and the creation refused: the one refusal after a change, and it needs
            // about 4 billion inodes in the image.
            let Some(free) = lowest_free(tx.conn, tx.first_gap.get())? else {
                tx.conn
                    .execute("delete from inode where id = ?", [ino as i64])?;
                return refuse(libc::ENOSPC);
            };
            clear_leftovers(tx.conn, free)?;
            tx.conn.execute(
                "update inode set id = ? where id = ?",
                [free as i64, ino as i64],
            )?;
            // Every number up to `free` is in use now.
            tx.first_gap.set(free + 1);
            ino = free;
        }
        tx.touch(ino);
        Ok(ino)
    }

    pub fn insert_row(&self, conn: &Connection) -> Result<Ino> {
        conn.prepare_cached("insert into inode values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")?
            .execute(params![
                (self.ino != 0).then_some(self.ino as i64),
                self.mode,
                self.uid,
                self.gid,
                self.rdev,
                self.nlink,
                self.flags,
                self.parent as i64,
                self.size as i64,
                self.alloc as i64,
                self.atime,
                self.mtime,
                self.ctime,
                self.btime,
            ])?;
        Ok(conn.last_insert_rowid() as u64)
    }

    /// Writes the inode back, and hides it from the readers until the commit.
    pub(super) fn save(&self, tx: &Tx<'_>) -> Result<()> {
        tx.touch(self.ino);
        tx.conn
            .prepare_cached(
                "update inode set mode = ?, uid = ?, gid = ?, nlink = ?, flags = ?, parent = ?, \
             size = ?, alloc = ?, atime = ?, mtime = ?, ctime = ? where id = ?",
            )?
            .execute(params![
                self.mode,
                self.uid,
                self.gid,
                self.nlink,
                self.flags,
                self.parent as i64,
                self.size as i64,
                self.alloc as i64,
                self.atime,
                self.mtime,
                self.ctime,
                self.ino as i64,
            ])?;
        Ok(())
    }

    /// For the inodes erased with their last name or user.
    pub fn is_orphan(&self) -> bool {
        self.nlink == 0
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

/// The lowest free number from `from` on, which must be 2 or more: every number
/// below `from` is in use. A number is free when the one before it is in use and
/// it is not, so the scan starts at the row before `from` and stops at the first
/// such pair. `None` when every number up to the last chunk id is in use.
fn lowest_free(conn: &Connection, from: Ino) -> Result<Option<Ino>> {
    let free = conn
        .prepare_cached(
            "select i.id + 1 from inode i \
             where i.id >= ? and i.id < ? and not exists (select 1 from inode j where j.id = i.id + 1) \
             order by i.id limit 1",
        )?
        .query_row(
            [from.max(2) as i64 - 1, MAX_INO as i64],
            |r| r.get::<_, i64>(0),
        )
        .optional()?;
    Ok(free.map(|n| n as Ino))
}

/// Removes what an earlier file left under `ino`. A file is erased with its chunks
/// and xattrs in one transaction, so nothing should be left. Should something be,
/// it belongs to no file, and must not show up in the new one.
fn clear_leftovers(conn: &Connection, ino: Ino) -> Result<()> {
    let first = (ino << CHUNK_BITS) as i64;
    let last = first | ((1 << CHUNK_BITS) - 1);
    conn.prepare_cached("delete from chunk where id between ? and ?")?
        .execute(params![first, last])?;
    conn.prepare_cached("delete from xattr where inode = ?")?
        .execute([ino as i64])?;
    Ok(())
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
            let mut inode = Inode::load(tx.conn, ino)?;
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
            Ok(inode)
        })
    }
}
