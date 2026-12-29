//! Names: directories, links, and the operations that create and remove files.
//!
//! A name is a row of `link`. The position of an entry in a listing is the row ID
//! of its link, and a file's `nlink` is the number of its links.

use rusqlite::{Connection, OptionalExtension, params};

use super::error::{Error, Result, refuse};
use super::inode::{Inode, columns, linked, now, parent_of};
use super::{Ino, Name, Store, Tx, acl, data, xattr};

const NAME_MAX: usize = 255;
/// Positions 1 and 2 of a listing are `.` and `..`.
const DOTS: u64 = 2;

const LOOKUP: &str = concat!(
    "select ",
    columns!(),
    " from link l join inode i on i.id = l.child_id where l.parent_id = ? and l.name = ?"
);

/// A name of a directory, as a listing has it: its position, the file it leads to,
/// and the name. See `Dirty::listings`.
pub(super) struct Entry {
    pub(super) rowid: i64,
    pub(super) child: Ino,
    pub(super) name: Vec<u8>,
}

/// Every name of a directory, in the order of a listing. Sorted by the database,
/// as the model has no index that gives the order: a listing of one chunk then
/// costs the whole directory, which is why the listings are remembered.
pub(super) fn entries(conn: &Connection, dir: Ino) -> Result<Vec<Entry>> {
    let mut query = conn.prepare_cached(
        "select rowid, child_id, name from link where parent_id = ? order by rowid",
    )?;
    let rows = query.query_map([dir as i64], |r| {
        Ok(Entry {
            rowid: r.get(0)?,
            child: r.get::<_, i64>(1)? as Ino,
            name: r
                .get_ref(2)?
                .as_bytes()
                .map_err(rusqlite::Error::from)?
                .to_vec(),
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

/// One line of a directory listing.
#[derive(Clone, Debug)]
pub struct DirItem {
    pub name: Vec<u8>,
    pub inode: Inode,
    /// Where to resume the listing after this entry.
    pub position: u64,
}

/// What to create.
#[derive(Clone, Copy, Debug, Default)]
pub struct New<'a> {
    /// Type and permissions, before the umask.
    pub mode: u32,
    pub umask: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    /// For symbolic links.
    pub target: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RenameMode {
    Replace,
    NoReplace,
    Exchange,
    /// Leaves a whiteout under the old name, as overlay filesystems need.
    Whiteout,
}

/// A name in a directory: its link, and the inode it leads to.
struct Dirent {
    rowid: i64,
    child: Ino,
}

fn check_name(name: &[u8]) -> Result<()> {
    if name.len() > NAME_MAX {
        return refuse(libc::ENAMETOOLONG);
    }
    if name.is_empty() || name == b"." || name == b".." || name.iter().any(|&c| c == b'/' || c == 0)
    {
        return refuse(libc::EINVAL);
    }
    Ok(())
}

fn find(conn: &Connection, parent: Ino, name: &[u8]) -> Result<Option<Dirent>> {
    Ok(conn
        .prepare_cached("select rowid, child_id from link where parent_id = ? and name = ?")?
        .query_row(params![parent as i64, Name(name)], |r| {
            Ok(Dirent {
                rowid: r.get(0)?,
                child: r.get::<_, i64>(1)? as u64,
            })
        })
        .optional()?)
}

/// Loads the directory something is created in, checking that the name is free.
fn load_target(conn: &Connection, parent: Ino, name: &[u8]) -> Result<Inode> {
    check_name(name)?;
    let dir = Inode::load_dir(conn, parent)?;
    if !linked(conn, parent)? {
        return refuse(libc::ENOENT);
    }
    match find(conn, parent, name)? {
        Some(_) => refuse(libc::EEXIST),
        None => Ok(dir),
    }
}

/// Adds a name of `child` in `parent`. `dir` says whether `child` is a directory.
fn add(tx: &Tx<'_>, parent: Ino, name: &[u8], child: Ino, dir: bool) -> Result<()> {
    tx.conn
        .prepare_cached("insert into link (parent_id, child_id, name) values (?, ?, ?)")?
        .execute(params![parent as i64, child as i64, Name(name)])?;
    if dir {
        tx.subdir(parent, 1);
    }
    Ok(())
}

/// Removes a name in `parent`. `dir` says whether the name leads to a directory.
fn delete(tx: &Tx<'_>, parent: Ino, entry: &Dirent, dir: bool) -> Result<()> {
    tx.conn
        .prepare_cached("delete from link where rowid = ?")?
        .execute([entry.rowid])?;
    if dir {
        tx.subdir(parent, -1);
    }
    Ok(())
}

/// How many names lead to `ino`: the link count of a file. Only a count, so that
/// `link` does not add up the file's blocks for it.
fn names_of(conn: &Connection, ino: Ino) -> Result<u32> {
    let names: i64 = conn
        .prepare_cached("select count(*) from link where child_id = ?")?
        .query_row([ino as i64], |r| r.get(0))?;
    Ok(names as u32)
}

fn is_empty(conn: &Connection, dir: Ino) -> Result<bool> {
    Ok(!conn
        .prepare_cached("select 1 from link where parent_id = ? limit 1")?
        .exists([dir as i64])?)
}

/// Whether `dir` is `ancestor` or lies below it.
fn is_below(conn: &Connection, mut dir: Ino, ancestor: Ino) -> Result<bool> {
    loop {
        if dir == ancestor {
            return Ok(true);
        }
        let parent = parent_of(conn, dir)?;
        if parent == dir {
            return Ok(false);
        }
        dir = parent;
    }
}

/// Builds the inode of a new file, and writes it with what comes along: the ACL
/// inherited from its directory, the target of a symlink.
fn create_inode(tx: &Tx<'_>, dir: &Inode, new: &New<'_>) -> Result<Inode> {
    let now = now();
    let mut inode = Inode {
        ino: 0,
        mode: new.mode,
        uid: new.uid,
        gid: new.gid,
        rdev: 0,
        nlink: 0,
        parent: 0,
        size: 0,
        alloc: 0,
        atime: now,
        mtime: now,
        ctime: now,
        btime: now,
    };
    if matches!(inode.kind(), libc::S_IFBLK | libc::S_IFCHR) {
        inode.rdev = new.rdev;
    }
    // A setgid directory gives its group to its content.
    if dir.mode & libc::S_ISGID != 0 {
        inode.gid = dir.gid;
        if inode.is_dir() {
            inode.mode |= libc::S_ISGID;
        }
    }
    let symlink = inode.kind() == libc::S_IFLNK;
    let inherited = if symlink {
        None
    } else {
        xattr::load(tx.conn, dir.ino, acl::DEFAULT)?
    };
    // A default ACL takes the place of the umask.
    let access = match &inherited {
        Some(raw) => Some(acl::Acl::parse(raw)?.inherit(inode.mode)),
        None => {
            if !symlink {
                inode.mode &= !(new.umask & 0o777);
            }
            None
        }
    };
    if let Some(access) = &access {
        inode.mode = (inode.mode & !0o777) | access.mode();
    }
    inode.ino = inode.insert(tx)?;
    if let Some(access) = access.filter(|a| a.is_extended()) {
        xattr::store(tx.conn, inode.ino, acl::ACCESS, &access.to_bytes())?;
    }
    if let (true, Some(raw)) = (inode.is_dir(), &inherited) {
        xattr::store(tx.conn, inode.ino, acl::DEFAULT, raw)?;
    }
    if !new.target.is_empty() {
        data::write(tx.conn, &mut inode, 0, new.target)?;
    }
    if inode.size != 0 {
        inode.save(tx)?;
    }
    Ok(inode)
}

/// A name of `inode` was removed. Returns true if it was the last one.
fn unlinked(tx: &Tx<'_>, mut inode: Inode, now: i64) -> Result<bool> {
    inode.ctime = now;
    inode.save(tx)?;
    Ok(!linked(tx.conn, inode.ino)?)
}

/// A directory got or lost an entry.
fn changed(tx: &Tx<'_>, dir: &mut Inode, now: i64) -> Result<()> {
    dir.mtime = now;
    dir.ctime = now;
    dir.save(tx)
}

impl Store {
    /// `None` when there is no such name.
    pub fn lookup(&self, parent: Ino, name: &[u8]) -> Result<Option<Inode>> {
        if name.len() > NAME_MAX {
            return refuse(libc::ENAMETOOLONG);
        }
        if name == b"." {
            // A file has no `.`, as it has no entries: the lookup is refused, as `..` is.
            return self
                .view_with(
                    parent,
                    |conn, counts| {
                        Inode::load_dir(conn, parent)?;
                        Inode::load(conn, parent, counts)
                    },
                    |_, _| {},
                )
                .map(Some);
        }
        if name == b".." {
            let up = self.view(parent, |conn| {
                Inode::load_dir(conn, parent)?;
                parent_of(conn, parent)
            })?;
            return self.getattr(up).map(Some);
        }
        self.view_with(
            parent,
            |conn, counts| {
                let found = conn
                    .prepare_cached(LOOKUP)?
                    .query_row(params![parent as i64, Name(name)], Inode::from_row)
                    .optional()?
                    .map(|inode| inode.counted(conn, counts))
                    .transpose()?;
                if found.is_none() {
                    // Tells a missing name from a missing or unsuitable parent.
                    Inode::load_dir(conn, parent)?;
                }
                Ok(found)
            },
            |found, dirty| {
                if let Some(inode) = found {
                    dirty(inode.ino)
                }
            },
        )
    }

    /// At most `max` entries that follow `position`, 0 being the start.
    pub fn list(&self, dir: Ino, position: u64, max: usize) -> Result<Vec<DirItem>> {
        let mut items = Vec::new();
        if position < DOTS {
            let (inode, up) = self.view_with(
                dir,
                |conn, counts| {
                    Inode::load_dir(conn, dir)?;
                    Ok((Inode::load(conn, dir, counts)?, parent_of(conn, dir)?))
                },
                |_, _| {},
            )?;
            let parent = self.getattr(up)?;
            if position == 0 {
                items.push(DirItem {
                    name: b".".to_vec(),
                    inode,
                    position: 1,
                });
            }
            items.push(DirItem {
                name: b"..".to_vec(),
                inode: parent,
                position: 2,
            });
        }
        let after = position.saturating_sub(DOTS) as i64;
        let limit = max.saturating_sub(items.len());
        let rest = self.view_with(
            dir,
            |conn, counts| {
                let entries = counts.listing(conn, dir)?;
                let start = entries.partition_point(|e| e.rowid <= after);
                let mut rest = Vec::new();
                for e in entries[start..].iter().take(limit) {
                    match Inode::load(conn, e.child, counts) {
                        Ok(inode) => rest.push(DirItem {
                            name: e.name.clone(),
                            inode,
                            position: e.rowid as u64 + DOTS,
                        }),
                        // A name keeps its file, so this does not happen. A listing
                        // goes on past what cannot be read.
                        Err(Error::Errno(libc::ENOENT)) => {}
                        Err(e) => return Err(e),
                    }
                }
                Ok(rest)
            },
            |items, dirty| items.iter().for_each(|i| dirty(i.inode.ino)),
        )?;
        items.extend(rest);
        Ok(items)
    }

    /// Creates anything that has a name: file, directory, link, device.
    pub fn create(&self, parent: Ino, name: &[u8], new: &New<'_>) -> Result<Inode> {
        self.mutate(4096, |tx| {
            let mut dir = load_target(tx.conn, parent, name)?;
            let inode = create_inode(tx, &dir, new)?;
            add(tx, parent, name, inode.ino, inode.is_dir())?;
            changed(tx, &mut dir, inode.ctime)?;
            Inode::load(tx.conn, inode.ino, &tx.counts())
        })
    }

    /// Creates a file without a name (`O_TMPFILE`), already held once so that it
    /// is not erased at once.
    pub fn create_unnamed(&self, parent: Ino, new: &New<'_>) -> Result<Inode> {
        let inode = self.mutate(4096, |tx| {
            let dir = Inode::load_dir(tx.conn, parent)?;
            let inode = create_inode(tx, &dir, new)?;
            Inode::load(tx.conn, inode.ino, &tx.counts())
        })?;
        self.hold(inode.ino);
        self.orphaned(inode.ino);
        Ok(inode)
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        self.view(ino, |conn| {
            let inode = Inode::load_row(conn, ino)?;
            if inode.kind() != libc::S_IFLNK {
                return refuse(libc::EINVAL);
            }
            data::read_all(conn, &inode)
        })
    }

    /// Gives one more name to a file, or a first one to an unnamed file.
    pub fn link(&self, ino: Ino, parent: Ino, name: &[u8]) -> Result<Inode> {
        let inode = self.mutate(4096, |tx| {
            let mut dir = load_target(tx.conn, parent, name)?;
            let mut inode = Inode::load_row(tx.conn, ino)?;
            if inode.is_dir() {
                return refuse(libc::EPERM);
            }
            if names_of(tx.conn, ino)? == u32::MAX {
                return refuse(libc::EMLINK);
            }
            inode.ctime = now();
            inode.save(tx)?;
            add(tx, parent, name, ino, false)?;
            changed(tx, &mut dir, inode.ctime)?;
            Inode::load(tx.conn, ino, &tx.counts())
        })?;
        if inode.nlink == 1 {
            self.adopted(ino);
        }
        Ok(inode)
    }

    pub fn unlink(&self, parent: Ino, name: &[u8]) -> Result<()> {
        self.remove(parent, name, false)
    }

    pub fn rmdir(&self, parent: Ino, name: &[u8]) -> Result<()> {
        match name {
            b"." => return refuse(libc::EINVAL),
            b".." => return refuse(libc::ENOTEMPTY),
            _ => {}
        }
        self.remove(parent, name, true)
    }

    /// Removes a name. The inode follows if it was the last one and nobody uses it.
    fn remove(&self, parent: Ino, name: &[u8], is_dir: bool) -> Result<()> {
        check_name(name)?;
        let orphan = self.mutate(0, |tx| {
            let mut dir = Inode::load_dir(tx.conn, parent)?;
            let Some(entry) = find(tx.conn, parent, name)? else {
                return refuse(libc::ENOENT);
            };
            let inode = Inode::load_row(tx.conn, entry.child)?;
            match (is_dir, inode.is_dir()) {
                (true, false) => return refuse(libc::ENOTDIR),
                (false, true) => return refuse(libc::EISDIR),
                (true, true) if !is_empty(tx.conn, inode.ino)? => return refuse(libc::ENOTEMPTY),
                _ => {}
            }
            let now = now();
            delete(tx, parent, &entry, inode.is_dir())?;
            changed(tx, &mut dir, now)?;
            Ok(unlinked(tx, inode, now)?.then_some(entry.child))
        })?;
        if let Some(ino) = orphan {
            self.orphaned(ino);
        }
        Ok(())
    }

    /// Moves `parent/name` to `to/new_name`. `who` owns the whiteout, if any.
    pub fn rename(
        &self,
        parent: Ino,
        name: &[u8],
        to: Ino,
        new_name: &[u8],
        mode: RenameMode,
        who: (u32, u32),
    ) -> Result<()> {
        check_name(name)?;
        check_name(new_name)?;
        let orphan = self.mutate(
            if mode == RenameMode::Exchange {
                0
            } else {
                4096
            },
            |tx| {
                let conn = tx.conn;
                let mut from_dir = Inode::load_dir(conn, parent)?;
                let mut to_dir = Inode::load_dir(conn, to)?;
                let Some(entry) = find(conn, parent, name)? else {
                    return refuse(libc::ENOENT);
                };
                if !linked(conn, to)? {
                    return refuse(libc::ENOENT);
                }
                let target = find(conn, to, new_name)?;
                match (mode, &target) {
                    (RenameMode::NoReplace, Some(_)) => return refuse(libc::EEXIST),
                    (RenameMode::Exchange, None) => return refuse(libc::ENOENT),
                    _ => {}
                }
                // Two names of the same file: nothing to do, says POSIX.
                if target.as_ref().is_some_and(|t| t.child == entry.child) {
                    return Ok(None);
                }
                let mut moved = Inode::load_row(conn, entry.child)?;
                let mut replaced = target
                    .as_ref()
                    .map(|t| Inode::load_row(conn, t.child))
                    .transpose()?;
                if moved.is_dir() && is_below(conn, to, moved.ino)? {
                    return refuse(libc::EINVAL);
                }
                if let Some(replaced) = &replaced {
                    if mode == RenameMode::Exchange {
                        if replaced.is_dir() && is_below(conn, parent, replaced.ino)? {
                            return refuse(libc::EINVAL);
                        }
                    } else {
                        match (moved.is_dir(), replaced.is_dir()) {
                            (true, false) => return refuse(libc::ENOTDIR),
                            (false, true) => return refuse(libc::EISDIR),
                            (true, true) if !is_empty(conn, replaced.ino)? => {
                                return refuse(libc::ENOTEMPTY);
                            }
                            _ => {}
                        }
                    }
                }

                let now = now();
                let mut orphan = None;
                if mode == RenameMode::Exchange {
                    if let (Some(target), Some(replaced)) = (&target, &mut replaced) {
                        let mut swap =
                            conn.prepare_cached("update link set child_id = ? where rowid = ?")?;
                        swap.execute([replaced.ino as i64, entry.rowid])?;
                        swap.execute([moved.ino as i64, target.rowid])?;
                        // Each directory gives the subdirectory it had and takes the other's.
                        let (gives, takes) = (moved.is_dir() as i64, replaced.is_dir() as i64);
                        tx.subdir(parent, takes - gives);
                        tx.subdir(to, gives - takes);
                        replaced.ctime = now;
                        replaced.save(tx)?;
                    }
                } else {
                    if let (Some(target), Some(replaced)) = (&target, replaced) {
                        delete(tx, to, target, replaced.is_dir())?;
                        let ino = replaced.ino;
                        orphan = unlinked(tx, replaced, now)?.then_some(ino);
                    }
                    conn.prepare_cached("update link set parent_id = ?, name = ? where rowid = ?")?
                        .execute(params![to as i64, Name(new_name), entry.rowid])?;
                    if moved.is_dir() {
                        tx.subdir(parent, -1);
                        tx.subdir(to, 1);
                    }
                    if mode == RenameMode::Whiteout {
                        let new = New {
                            mode: libc::S_IFCHR,
                            uid: who.0,
                            gid: who.1,
                            ..New::default()
                        };
                        let whiteout = create_inode(tx, &from_dir, &new)?;
                        add(tx, parent, name, whiteout.ino, false)?;
                    }
                }
                moved.ctime = now;
                moved.save(tx)?;
                if parent == to {
                    changed(tx, &mut from_dir, now)?;
                } else {
                    changed(tx, &mut from_dir, now)?;
                    changed(tx, &mut to_dir, now)?;
                }
                Ok(orphan)
            },
        )?;
        if let Some(ino) = orphan {
            self.orphaned(ino);
        }
        Ok(())
    }
}
