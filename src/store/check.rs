//! Verifies an image: that SQLite finds it sound, and that everything the store
//! takes for granted holds.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::Connection;

use super::error::Result;
use super::{Ino, ROOT, STEPS, Step, not_wal, resolve, schema, take};

/// Lists what is wrong with an image, in sentences. Nothing is written to the
/// image or to its `-wal`, which is read as it is. SQLite may create an empty
/// `-wal` and a `-shm` index beside an image that has none: neither holds data.
pub fn check(path: &Path) -> Result<Vec<String>> {
    check_with(path, STEPS)
}

/// As [`check`], for an image read as the version whose format history is `steps`.
/// An image of another format is refused before anything is read from it.
pub fn check_with(path: &Path, steps: &[Step]) -> Result<Vec<String>> {
    // Resolved first: the `-wal` that SQLite reads is the one beside the file a link leads to.
    let path = &resolve(path)?;
    // Declared first to be released last, after the connection.
    let _image = take(path, false)?;
    let conn = schema::open_read_only(path, 16 << 10, schema::format_of(steps))?;
    let mut problems = Vec::new();
    // `open` refuses an image in another mode, and so does `mount`: a check that passed
    // it would say the image is sound while it cannot be mounted. Reading the mode
    // writes nothing.
    let mode: String = conn.query_row("pragma journal_mode", [], |r| r.get(0))?;
    if mode != "wal" {
        problems.push(not_wal(path, &mode));
    }
    let mut integrity = conn.prepare("pragma integrity_check")?;
    for line in integrity.query_map([], |r| r.get::<_, String>(0))? {
        let line = line?;
        if line != "ok" {
            problems.push(format!("sqlite: {line}"));
        }
    }
    drop(integrity);
    check_triggers(&conn, &mut problems)?;
    check_foreign_keys(&conn, &mut problems)?;
    check_tree(&conn, &mut problems)?;
    check_data(&conn, &mut problems)?;
    check_allocation(&conn, &mut problems)?;
    Ok(problems)
}

/// The triggers of `schema` keep the blocks of a file from overlapping and the count of
/// its bytes. An image without one is not kept by its rules, and the other checks say
/// little about it.
fn check_triggers(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let present: HashSet<String> = conn
        .prepare("select name from sqlite_schema where type = 'trigger'")?
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    for name in schema::TRIGGERS {
        if !present.contains(name) {
            problems.push(format!(
                "the image has no trigger {name}: the rule it keeps is not kept by the image"
            ));
        }
    }
    Ok(())
}

/// The bytes that each inode says its blocks hold are the bytes they hold. The row
/// is changed in the transaction of each change of the blocks, so a difference is
/// a change that missed it.
fn check_allocation(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut query = conn.prepare(
        "select i.id, i.allocated, ifnull(s.bytes, 0) \
         from inode i left join (select inode_id, sum(length(data)) as bytes from block group by inode_id) s \
         on s.inode_id = i.id \
         where i.allocated != ifnull(s.bytes, 0)",
    )?;
    for row in query.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (ino, allocated, bytes) = row?;
        problems.push(format!(
            "inode {ino} holds {bytes} bytes in its blocks, but its allocation is {allocated}"
        ));
    }
    Ok(())
}

/// Every row refers to rows that exist.
fn check_foreign_keys(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut query = conn.prepare("pragma foreign_key_check")?;
    let mut rows = query.query([])?;
    while let Some(r) = rows.next()? {
        let (table, rowid, parent): (String, Option<i64>, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?);
        problems.push(format!(
            "row {} of {table} refers to a missing row of {parent}",
            rowid.map_or_else(|| "?".to_string(), |r| r.to_string())
        ));
    }
    Ok(())
}

/// Every name leads from a directory, and every directory that holds names has
/// one itself. Every directory has one name, except the root, which has none, and
/// every directory leads to the root.
fn check_tree(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut names: HashMap<Ino, u32> = HashMap::new();
    let mut parents: HashMap<Ino, Ino> = HashMap::new();
    let mut holders: HashSet<Ino> = HashSet::new();
    let mut query = conn.prepare(
        "select l.parent_id, l.child_id, ifnull(p.mode, 0), ifnull(c.mode, 0), hex(l.name) \
         from link l left join inode p on p.id = l.parent_id left join inode c on c.id = l.child_id",
    )?;
    let mut rows = query.query([])?;
    let is_dir = |mode: u32| mode & libc::S_IFMT == libc::S_IFDIR;
    while let Some(r) = rows.next()? {
        let (parent, child) = (r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64);
        let name: String = r.get(4)?;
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
        *names.entry(child).or_default() += 1;
        holders.insert(parent);
        if is_dir(mode) && parents.insert(child, parent).is_some() {
            problems.push(format!("directory {child} has more than one name"));
        }
    }
    if names.contains_key(&ROOT) {
        problems.push("the root has a name".to_string());
    }
    // A directory without a name, holding entries, is damage: the mount would erase
    // it with its entries, and then the files they name.
    for &dir in &holders {
        if dir != ROOT && !names.contains_key(&dir) {
            problems.push(format!("directory {dir} holds entries but has no name"));
        }
    }
    // Every directory has one parent, so whatever does not lead to the root is
    // in a loop, or in a directory nobody names.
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

/// Every block belongs to a file, holds the bytes of its range, and lies within the
/// size. A block may be of any length: a block written with SQL is read as it is, and
/// Flocon's own writes are cut at `BLOCK_SIZE` before they are stored. The blocks of a
/// file never overlap: once sorted by their first byte, each one starts after the one
/// before it ends, and it is enough to compare neighbours, since an overlap is then
/// between two of them.
fn check_data(conn: &Connection, problems: &mut Vec<String>) -> Result<()> {
    let mut query = conn.prepare(
        "select b.inode_id, b.first_byte, b.last_byte, length(b.data), i.size \
         from block b left join inode i on i.id = b.inode_id",
    )?;
    let mut rows = query.query([])?;
    while let Some(r) = rows.next()? {
        let (ino, first, last) = (
            r.get::<_, i64>(0)? as u64,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
        );
        let len: Option<i64> = r.get(3)?;
        let Some(size) = r.get::<_, Option<i64>>(4)? else {
            problems.push(format!(
                "a block at byte {first} belongs to inode {ino}, which does not exist"
            ));
            continue;
        };
        if first < 0 {
            problems.push(format!(
                "a block of inode {ino} starts at byte {first}, before byte 0"
            ));
        }
        if let Some(len) = len
            && len != last - first + 1
        {
            problems.push(format!(
                "a block of inode {ino} covers bytes {first} to {last}, but holds {len} bytes"
            ));
        }
        if first >= size {
            problems.push(format!(
                "a block of inode {ino} at byte {first} is past the end"
            ));
        } else if last >= size {
            problems.push(format!(
                "a block of inode {ino} at byte {first} reaches past the end"
            ));
        }
    }
    let mut query = conn.prepare(
        "select inode_id, first_byte, last_byte, next_first, next_last from (\
             select inode_id, first_byte, last_byte, \
                 lead(first_byte) over w as next_first, lead(last_byte) over w as next_last \
             from block window w as (partition by inode_id order by first_byte, last_byte)\
         ) where next_first <= last_byte",
    )?;
    for row in query.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
        ))
    })? {
        let (ino, first, last, next_first, next_last) = row?;
        problems.push(format!(
            "inode {ino} has blocks at bytes {first} to {last} and {next_first} to {next_last}, which overlap"
        ));
    }
    Ok(())
}
