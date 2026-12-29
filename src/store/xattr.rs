//! Extended attributes.

use rusqlite::{Connection, OptionalExtension, params};

use super::error::{Result, refuse};
use super::inode::{HAS_ACCESS_ACL, HAS_CAPS, HAS_DEFAULT_ACL, HAS_XATTR, Inode, now};
use super::{Ino, Store, acl};

pub const CAPS: &[u8] = b"security.capability";
/// Limits of the kernel's interface.
const NAME_MAX: usize = 255;
const VALUE_MAX: usize = 65536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetMode {
    Any,
    Create,
    Replace,
}

/// The flag that spares a query when an inode lacks this attribute.
fn flag_of(name: &[u8]) -> u32 {
    match name {
        CAPS => HAS_CAPS,
        acl::ACCESS => HAS_ACCESS_ACL,
        acl::DEFAULT => HAS_DEFAULT_ACL,
        _ => 0,
    }
}

pub fn load(conn: &Connection, ino: Ino, name: &[u8]) -> Result<Option<Vec<u8>>> {
    Ok(conn
        .prepare_cached("select value from xattr where inode_id = ? and name = ?")?
        .query_row(params![ino as i64, name], |r| r.get(0))
        .optional()?)
}

/// Writes an attribute. The caller saves the inode.
pub fn store(conn: &Connection, inode: &mut Inode, name: &[u8], value: &[u8]) -> Result<()> {
    conn.prepare_cached("insert or replace into xattr (inode_id, name, value) values (?, ?, ?)")?
        .execute(params![inode.ino as i64, name, value])?;
    inode.flags |= HAS_XATTR | flag_of(name);
    Ok(())
}

/// Removes an attribute and says whether it was there. The caller saves the inode.
pub fn delete(conn: &Connection, inode: &mut Inode, name: &[u8]) -> Result<bool> {
    let found = conn
        .prepare_cached("delete from xattr where inode_id = ? and name = ?")?
        .execute(params![inode.ino as i64, name])?;
    inode.flags &= !flag_of(name);
    Ok(found > 0)
}

impl Store {
    pub fn getxattr(&self, ino: Ino, name: &[u8]) -> Result<Vec<u8>> {
        self.view(ino, |conn| {
            let inode = Inode::load_row(conn, ino)?;
            if inode.flags & HAS_XATTR == 0 {
                return refuse(libc::ENODATA);
            }
            match load(conn, ino, name)? {
                Some(value) => Ok(value),
                None => refuse(libc::ENODATA),
            }
        })
    }

    /// `drop_sgid` is set when an ACL is written by someone outside the group.
    pub fn setxattr(
        &self,
        ino: Ino,
        name: &[u8],
        value: &[u8],
        how: SetMode,
        drop_sgid: bool,
    ) -> Result<()> {
        if name.is_empty() || name.len() > NAME_MAX {
            return refuse(libc::ERANGE);
        }
        if value.len() > VALUE_MAX {
            return refuse(libc::E2BIG);
        }
        self.mutate(value.len() as u64, |tx| {
            let mut inode = Inode::load_row(tx.conn, ino)?;
            if how != SetMode::Any {
                match (load(tx.conn, ino, name)?.is_some(), how) {
                    (true, SetMode::Create) => return refuse(libc::EEXIST),
                    (false, SetMode::Replace) => return refuse(libc::ENODATA),
                    _ => {}
                }
            }
            let mut keep = true;
            if name == acl::ACCESS {
                let list = acl::Acl::parse(value)?;
                inode.mode = (inode.mode & !0o777) | list.mode();
                if drop_sgid {
                    inode.mode &= !libc::S_ISGID;
                }
                // The mode says it all: there is nothing left to store.
                keep = list.is_extended();
            } else if name == acl::DEFAULT {
                if !inode.is_dir() {
                    return refuse(libc::EACCES);
                }
                acl::Acl::parse(value)?;
            }
            if keep {
                store(tx.conn, &mut inode, name, value)?;
            } else {
                delete(tx.conn, &mut inode, name)?;
            }
            inode.ctime = now();
            inode.save(tx)
        })
    }

    pub fn removexattr(&self, ino: Ino, name: &[u8]) -> Result<()> {
        self.mutate(0, |tx| {
            let mut inode = Inode::load_row(tx.conn, ino)?;
            if !delete(tx.conn, &mut inode, name)? {
                return refuse(libc::ENODATA);
            }
            inode.ctime = now();
            inode.save(tx)
        })
    }

    /// The names, each followed by a NUL, as `listxattr` returns them.
    pub fn listxattr(&self, ino: Ino) -> Result<Vec<u8>> {
        self.view(ino, |conn| {
            if Inode::load_row(conn, ino)?.flags & HAS_XATTR == 0 {
                return Ok(Vec::new());
            }
            let mut names = Vec::new();
            let mut query = conn.prepare_cached("select name from xattr where inode_id = ?")?;
            let mut rows = query.query([ino as i64])?;
            while let Some(row) = rows.next()? {
                names.extend_from_slice(row.get_ref(0)?.as_bytes().map_err(rusqlite::Error::from)?);
                names.push(0);
            }
            Ok(names)
        })
    }
}
