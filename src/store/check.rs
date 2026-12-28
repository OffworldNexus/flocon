//! Verifies an image: that SQLite finds it sound, and that everything the store
//! takes for granted holds.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::Connection;

use super::error::Result;
use super::inode::{HAS_ACCESS_ACL, HAS_CAPS, HAS_DEFAULT_ACL, HAS_XATTR, Inode, columns};
use super::{CHUNK, CHUNK_BITS, Ino, ROOT, acl, resolve, schema, take, xattr};

/// Lists what is wrong with an image, in sentences. Nothing is written to the
/// image or to its `-wal`, which is read as it is. SQLite may create an empty
/// `-wal` and a `-shm` index beside an image that has none: neither holds data.
pub fn check(path: &Path) -> Result<Vec<String>> {
    // Resolved first: the `-wal` that SQLite reads is the one beside the file a link leads to.
    let path = &resolve(path)?;
    // Declared first to be released last, after the connection.
    let _image = take(path, false)?;
    let conn = schema::open_read_only(path, 16 << 10)?;
    let mut problems = Vec::new();
    let mut integrity = conn.prepare("pragma integrity_check")?;
    for line in integrity.query_map([], |r| r.get::<_, String>(0))? {
        let line = line?;
        if line != "ok" {
            problems.push(format!("sqlite: {line}"));
        }
    }
    drop(integrity);
    check_tree(&conn, &mut problems)?;
    check_data(&conn, &mut problems)?;
    check_xattrs(&conn, &mut problems)?;
    Ok(problems)
}

/// Every inode is reachable from the root as many times as it says.
fn check_tree(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut names: HashMap<Ino, u32> = HashMap::new();
    let mut parents: HashMap<Ino, Ino> = HashMap::new();
    let mut query = conn.prepare(
        "select d.parent, d.child, ifnull(p.mode, 0), ifnull(c.mode, 0), ifnull(c.parent, 0), hex(d.name) \
         from dirent d left join inode p on p.id = d.parent left join inode c on c.id = d.child",
    )?;
    let mut rows = query.query([])?;
    let is_dir = |mode: u32| mode & libc::S_IFMT == libc::S_IFDIR;
    while let Some(r) = rows.next()? {
        let (parent, child) = (r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64);
        let name: String = r.get(5)?;
        if !is_dir(r.get(2)?) {
            problems.push(format!(
                "entry {name} is in inode {parent}, which is not a directory"
            ));
        }
        let mode: u32 = r.get(3)?;
        if mode == 0 {
            problems.push(format!(
                "entry {name} of directory {parent} leads to inode {child}, which does not exist"
            ));
        }
        if is_dir(mode) {
            *names.entry(parent).or_default() += 1;
            let known = r.get::<_, i64>(4)? as u64;
            if known != parent || parents.insert(child, parent).is_some() {
                problems.push(format!(
                    "directory {child} is in {parent}, but its parent is {known}"
                ));
            }
        } else {
            *names.entry(child).or_default() += 1;
        }
    }
    let mut query = conn.prepare(concat!("select ", columns!(), " from inode i"))?;
    for inode in query.query_map([], Inode::from_row)? {
        let inode = inode?;
        let count = names.get(&inode.ino).copied().unwrap_or(0);
        let expected = match inode.is_dir() {
            // Itself, its name in its parent, and the `..` of its children.
            true if inode.ino == ROOT || parents.contains_key(&inode.ino) => count + 2,
            _ => count,
        };
        if inode.nlink != expected {
            problems.push(format!(
                "inode {} has {} links, not {expected}",
                inode.ino, inode.nlink
            ));
        }
    }
    // Every directory has one parent, so whatever does not lead to the root is
    // in a loop.
    for &dir in parents.keys() {
        let mut seen = HashSet::new();
        let mut at = dir;
        while at != ROOT {
            match parents.get(&at) {
                Some(&parent) if seen.insert(at) => at = parent,
                _ => {
                    problems.push(format!("directory {dir} is not below the root"));
                    break;
                }
            }
        }
    }
    Ok(())
}

/// Every chunk belongs to a file, and sizes add up.
fn check_data(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut alloc: HashMap<Ino, u64> = HashMap::new();
    let mut query = conn.prepare(&format!(
        "select c.id >> {CHUNK_BITS}, c.id & {}, length(c.data), i.size, \
         case when i.size < (c.id & {}) * {CHUNK} + length(c.data) \
         then substr(c.data, max(i.size - (c.id & {}) * {CHUNK}, 0) + 1) end \
         from chunk c left join inode i on i.id = c.id >> {CHUNK_BITS}",
        (1u64 << CHUNK_BITS) - 1,
        (1u64 << CHUNK_BITS) - 1,
        (1u64 << CHUNK_BITS) - 1,
    ))?;
    let mut rows = query.query([])?;
    while let Some(r) = rows.next()? {
        let (ino, index, len) = (
            r.get::<_, i64>(0)? as u64,
            r.get::<_, i64>(1)? as u64,
            r.get::<_, i64>(2)? as u64,
        );
        let Some(size) = r.get::<_, Option<i64>>(3)? else {
            problems.push(format!(
                "chunk {index} belongs to inode {ino}, which does not exist"
            ));
            continue;
        };
        *alloc.entry(ino).or_default() += len;
        if len == 0 || len > CHUNK as u64 {
            problems.push(format!("chunk {index} of inode {ino} has {len} bytes"));
        }
        if index * CHUNK as u64 >= size as u64 {
            problems.push(format!("chunk {index} of inode {ino} is past the end"));
        }
        if r.get::<_, Option<Vec<u8>>>(4)?
            .is_some_and(|tail| tail.iter().any(|&b| b != 0))
        {
            problems.push(format!("inode {ino} has data past the end"));
        }
    }
    let mut query = conn.prepare("select id, alloc from inode")?;
    for row in query.query_map([], |r| {
        Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
    })? {
        let (ino, stored) = row?;
        let actual = alloc.get(&ino).copied().unwrap_or(0);
        if stored != actual {
            problems.push(format!(
                "inode {ino} says it stores {stored} bytes instead of {actual}"
            ));
        }
    }
    Ok(())
}

/// Every attribute belongs to an inode, whose flags announce it.
fn check_xattrs(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut query = conn.prepare(
        "select x.inode, x.name, i.flags from xattr x left join inode i on i.id = x.inode",
    )?;
    let mut rows = query.query([])?;
    while let Some(r) = rows.next()? {
        let ino: i64 = r.get(0)?;
        let name: Vec<u8> = r.get(1)?;
        let needed = HAS_XATTR
            | match name.as_slice() {
                acl::ACCESS => HAS_ACCESS_ACL,
                acl::DEFAULT => HAS_DEFAULT_ACL,
                xattr::CAPS => HAS_CAPS,
                _ => 0,
            };
        match r.get::<_, Option<u32>>(2)? {
            None => problems.push(format!(
                "an extended attribute belongs to inode {ino}, which does not exist"
            )),
            Some(flags) if flags & needed != needed => problems.push(format!(
                "inode {ino} does not say it has attribute {}",
                String::from_utf8_lossy(&name)
            )),
            Some(_) => {}
        }
    }
    Ok(())
}
