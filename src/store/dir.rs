//! Names: directories, links, and the operations that create and remove files.

use rusqlite::{Connection, OptionalExtension, Row, params};

use super::error::{Result, refuse};
use super::inode::{HAS_DEFAULT_ACL, Inode, columns, now};
use super::{Ino, Store, Tx, acl, data, xattr};

const NAME_MAX: usize = 255;
/// Positions 1 and 2 of a listing are `.` and `..`.
const DOTS: u64 = 2;

const LOOKUP: &str = concat!(
    "select ",
    columns!(),
    " from dirent d join inode i on i.id = d.child where d.parent = ? and d.name = ?"
);
const LIST: &str = concat!(
    "select ",
    columns!(),
    ", d.name, d.id from dirent d indexed by dirent_list join inode i on i.id = d.child \
     where d.parent = ? and d.id > ? order by d.id limit ?"
);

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

/// A name in a directory, and the inode it leads to.
struct Dirent {
    id: i64,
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
        .prepare_cached("select id, child from dirent where parent = ? and name = ?")?
        .query_row(params![parent as i64, name], |r| {
            Ok(Dirent {
                id: r.get(0)?,
                child: r.get::<_, i64>(1)? as u64,
            })
        })
        .optional()?)
}

/// Loads the directory something is created in, checking that the name is free.
fn load_target(conn: &Connection, parent: Ino, name: &[u8]) -> Result<Inode> {
    check_name(name)?;
    let dir = Inode::load_dir(conn, parent)?;
    if dir.is_orphan() {
        return refuse(libc::ENOENT);
    }
    match find(conn, parent, name)? {
        Some(_) => refuse(libc::EEXIST),
        None => Ok(dir),
    }
}

fn add(tx: &Tx<'_>, parent: Ino, name: &[u8], child: Ino) -> Result<()> {
    tx.conn
        .prepare_cached("insert into dirent (parent, name, child) values (?, ?, ?)")?
        .execute(params![parent as i64, name, child as i64])?;
    Ok(())
}

fn delete(tx: &Tx<'_>, entry: &Dirent) -> Result<()> {
    tx.conn
        .prepare_cached("delete from dirent where id = ?")?
        .execute([entry.id])?;
    Ok(())
}

fn is_empty(conn: &Connection, dir: Ino) -> Result<bool> {
    Ok(!conn
        .prepare_cached("select 1 from dirent where parent = ? limit 1")?
        .exists([dir as i64])?)
}

/// Whether `dir` is `ancestor` or lies below it.
fn is_below(conn: &Connection, mut dir: Ino, ancestor: Ino) -> Result<bool> {
    loop {
        if dir == ancestor {
            return Ok(true);
        }
        let parent = Inode::load(conn, dir)?.parent;
        if parent == dir {
            return Ok(false);
        }
        dir = parent;
    }
}

/// Builds the inode of a new file, and writes it with what comes along: the ACL
/// inherited from its directory, the target of a symlink.
fn create_inode(tx: &Tx<'_>, dir: &Inode, new: &New<'_>, nlink: u32) -> Result<Inode> {
    let now = now();
    let mut inode = Inode {
        ino: 0,
        mode: new.mode,
        uid: new.uid,
        gid: new.gid,
        rdev: 0,
        nlink,
        flags: 0,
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
    if inode.is_dir() {
        inode.parent = dir.ino;
    }
    // A setgid directory gives its group to its content.
    if dir.mode & libc::S_ISGID != 0 {
        inode.gid = dir.gid;
        if inode.is_dir() {
            inode.mode |= libc::S_ISGID;
        }
    }
    let symlink = inode.kind() == libc::S_IFLNK;
    let inherited = if dir.flags & HAS_DEFAULT_ACL != 0 && !symlink {
        xattr::load(tx.conn, dir.ino, acl::DEFAULT)?
    } else {
        None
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
        xattr::store(tx.conn, &mut inode, acl::ACCESS, &access.to_bytes())?;
    }
    if let (true, Some(raw)) = (inode.is_dir(), &inherited) {
        xattr::store(tx.conn, &mut inode, acl::DEFAULT, raw)?;
    }
    if !new.target.is_empty() {
        data::write(tx.conn, &mut inode, 0, new.target)?;
    }
    if inode.flags != 0 || inode.size != 0 {
        inode.save(tx)?;
    }
    Ok(inode)
}

/// A name of `inode` was removed. Returns true if it was the last one.
fn unlinked(tx: &Tx<'_>, mut inode: Inode, now: i64) -> Result<bool> {
    // A directory has a second link, its own `.`.
    inode.nlink = if inode.is_dir() {
        0
    } else {
        inode.nlink.saturating_sub(1)
    };
    inode.ctime = now;
    inode.save(tx)?;
    Ok(inode.is_orphan())
}

/// A directory got or lost an entry.
fn changed(tx: &Tx<'_>, dir: &mut Inode, subdirs: i32, now: i64) -> Result<()> {
    dir.nlink = dir.nlink.saturating_add_signed(subdirs);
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
        if name == b"." || name == b".." {
            let dir = self.view(parent, |conn| Inode::load_dir(conn, parent))?;
            return if name == b"." {
                Ok(Some(dir))
            } else {
                self.getattr(dir.parent).map(Some)
            };
        }
        self.view_with(
            parent,
            |conn| {
                let found = conn
                    .prepare_cached(LOOKUP)?
                    .query_row(params![parent as i64, name], Inode::from_row)
                    .optional()?;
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
            let inode = self.view(dir, |conn| Inode::load_dir(conn, dir))?;
            let parent = self.getattr(inode.parent)?;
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
            |conn| {
                let read = |r: &Row<'_>| {
                    Ok(DirItem {
                        inode: Inode::from_row(r)?,
                        name: r.get(14)?,
                        position: r.get::<_, i64>(15)? as u64 + DOTS,
                    })
                };
                let mut query = conn.prepare_cached(LIST)?;
                let items = query.query_map(params![dir as i64, after, limit as i64], read)?;
                Ok(items.collect::<rusqlite::Result<Vec<_>>>()?)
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
            let is_dir = new.mode & libc::S_IFMT == libc::S_IFDIR;
            let inode = create_inode(tx, &dir, new, if is_dir { 2 } else { 1 })?;
            add(tx, parent, name, inode.ino)?;
            changed(tx, &mut dir, is_dir.into(), inode.ctime)?;
            Ok(inode)
        })
    }

    /// Creates a file without a name (`O_TMPFILE`), already held once so that it
    /// is not erased at once.
    pub fn create_unnamed(&self, parent: Ino, new: &New<'_>) -> Result<Inode> {
        let inode = self.mutate(4096, |tx| {
            let dir = Inode::load_dir(tx.conn, parent)?;
            create_inode(tx, &dir, new, 0)
        })?;
        self.hold(inode.ino);
        self.orphaned(inode.ino);
        Ok(inode)
    }

    pub fn readlink(&self, ino: Ino) -> Result<Vec<u8>> {
        self.view(ino, |conn| {
            let inode = Inode::load(conn, ino)?;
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
            let mut inode = Inode::load(tx.conn, ino)?;
            if inode.is_dir() {
                return refuse(libc::EPERM);
            }
            if inode.nlink == u32::MAX {
                return refuse(libc::EMLINK);
            }
            inode.nlink += 1;
            inode.ctime = now();
            inode.save(tx)?;
            add(tx, parent, name, ino)?;
            changed(tx, &mut dir, 0, inode.ctime)?;
            Ok(inode)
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
            let inode = Inode::load(tx.conn, entry.child)?;
            match (is_dir, inode.is_dir()) {
                (true, false) => return refuse(libc::ENOTDIR),
                (false, true) => return refuse(libc::EISDIR),
                (true, true) if !is_empty(tx.conn, inode.ino)? => return refuse(libc::ENOTEMPTY),
                _ => {}
            }
            let now = now();
            delete(tx, &entry)?;
            changed(tx, &mut dir, -i32::from(is_dir), now)?;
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
                if to_dir.is_orphan() {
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
                let mut moved = Inode::load(conn, entry.child)?;
                let mut replaced = target
                    .as_ref()
                    .map(|t| Inode::load(conn, t.child))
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
                // How many directories each side gains.
                let (mut from_gain, mut to_gain) =
                    (-i32::from(moved.is_dir()), i32::from(moved.is_dir()));
                let mut orphan = None;
                if mode == RenameMode::Exchange {
                    if let (Some(target), Some(replaced)) = (&target, &mut replaced) {
                        let mut swap =
                            conn.prepare_cached("update dirent set child = ? where id = ?")?;
                        swap.execute([replaced.ino as i64, entry.id])?;
                        swap.execute([moved.ino as i64, target.id])?;
                        if replaced.is_dir() {
                            replaced.parent = parent;
                            from_gain += 1;
                            to_gain -= 1;
                        }
                        replaced.ctime = now;
                        replaced.save(tx)?;
                    }
                } else {
                    if let (Some(target), Some(replaced)) = (&target, replaced) {
                        to_gain -= i32::from(replaced.is_dir());
                        delete(tx, target)?;
                        let ino = replaced.ino;
                        orphan = unlinked(tx, replaced, now)?.then_some(ino);
                    }
                    conn.prepare_cached("update dirent set parent = ?, name = ? where id = ?")?
                        .execute(params![to as i64, new_name, entry.id])?;
                    if mode == RenameMode::Whiteout {
                        let new = New {
                            mode: libc::S_IFCHR,
                            uid: who.0,
                            gid: who.1,
                            ..New::default()
                        };
                        let whiteout = create_inode(tx, &from_dir, &new, 1)?;
                        add(tx, parent, name, whiteout.ino)?;
                    }
                }
                if moved.is_dir() {
                    moved.parent = to;
                }
                moved.ctime = now;
                moved.save(tx)?;
                if parent == to {
                    changed(tx, &mut from_dir, from_gain + to_gain, now)?;
                } else {
                    changed(tx, &mut from_dir, from_gain, now)?;
                    changed(tx, &mut to_dir, to_gain, now)?;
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
