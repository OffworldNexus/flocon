//! The content of files.
//!
//! See `schema` for the blocks. A change is planned by `blocks` from the rows it overlaps,
//! under the writer's lock, and the plan says what it costs: the room it reserves, and whether
//! it writes stored bytes in place. A write over bytes that the rows hold in full is written into
//! them with SQLite's incremental blob I/O, in the same transaction: no row is added, cut or
//! removed, and the bytes held do not change. Any other change is applied as the plan lists it,
//! in this order: the bytes it stores are read first, the tail of a row that is cut is read before
//! that row is trimmed, then the rows no block keeps are deleted, the trimmed rows take their new
//! range, and the new blocks are inserted. A row keeps its id while it lives. Zeros of a null row
//! stay null. A row that is short of its range stays short, in the rows it is cut into as well:
//! what it does not hold reads as zeros, and `check` names it. A range with no block is a hole.
//!
//! The triggers of `schema` keep the blocks of a file from overlapping, whoever writes them. A
//! damaged image may have blocks that overlap: where two do, a read shows the bytes of the block
//! that starts later, as the engine at 9dc10fe did, and a write never writes them in place. Nothing lies past the end
//! of the file in a sound image: growing a file is only a matter of changing its size, and an
//! append runs no search. A damaged image may have a block past `size`: `check` reports it.

use std::borrow::Cow;
use std::cell::RefCell;

use rusqlite::blob::Blob;
use rusqlite::{Connection, MAIN_DB, OptionalExtension, Row, params};

use super::blocks::{
    self, Change, DataSource, InPlace, Kind, Plan, Reader, Sequence, SqliteDataSource, WorkingBlock,
};
use super::error::{Result, refuse};
use super::inode::{Inode, now};
use super::{BLOCK_SIZE, Error, Ino, MAX_SIZE, Store};

/// Blocks erased in one transaction at most, and the bytes they hold at most. A block
/// longer than the bytes left in the batch waits for the next one, unless it is the
/// first: then it is erased alone. Other operations wait for the transaction, and the
/// bytes bound what it writes to the log: 128 blocks of 64 KiB held 8 MiB.
pub(super) const ERASE_BLOCKS: i64 = 128;
pub(super) const ERASE_BYTES: i64 = 8 << 20;

/// A row of `block` as the scans select it: id, first byte, last byte, and the length of its
/// data, None when the data is null.
type Raw = (i64, i64, i64, Option<i64>);

fn raw(row: &Row<'_>) -> rusqlite::Result<Raw> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

/// The block of a row. A value that the model does not allow is damage.
fn block_of<'a>(raw: Raw) -> Result<WorkingBlock<'a>> {
    let (id, first, last, held) = raw;
    WorkingBlock::stored(
        id,
        from_sql(first)?,
        from_sql(last)?,
        held.map(from_sql).transpose()?,
    )
}

fn from_sql(n: i64) -> Result<u64> {
    u64::try_from(n).map_err(|_| Error::Image(format!("a block holds {n}: the image is damaged")))
}

fn to_sql(n: u64) -> Result<i64> {
    i64::try_from(n).map_or_else(|_| refuse(libc::EFBIG), Ok)
}

fn index(n: u64) -> Result<usize> {
    usize::try_from(n).map_or_else(|_| refuse(libc::EFBIG), Ok)
}

/// Calls `f` with each block of `ino` that overlaps `from..to`, in order of their first byte,
/// until `f` returns false.
///
/// The blocks of a file never overlap, so the block that covers `from`, if one does, is the last
/// one that starts at or before it, and the blocks after it that start inside the range are the
/// rest. Each is one search of the index, whatever the length of the blocks: no search scans the
/// blocks of the file.
fn scan<'a>(
    conn: &Connection,
    ino: Ino,
    from: u64,
    to: u64,
    mut f: impl FnMut(WorkingBlock<'a>) -> Result<bool>,
) -> Result<()> {
    if from >= to {
        return Ok(());
    }
    #[cfg(test)]
    SEARCHES.with(|s| s.set(s.get() + 1));
    let covering = conn
        .prepare_cached(
            "select id, first_byte, last_byte, length(data) from block \
             where inode_id = ? and first_byte <= ? order by first_byte desc limit 1",
        )?
        .query_row(params![to_sql(ino)?, to_sql(from)?], raw)
        .optional()?;
    if let Some(raw) = covering {
        let block = block_of(raw)?;
        if block.last_byte >= from && !f(block)? {
            return Ok(());
        }
    }
    let mut query = conn.prepare_cached(
        "select id, first_byte, last_byte, length(data) from block \
         where inode_id = ? and first_byte > ? and first_byte < ? order by first_byte",
    )?;
    let mut rows = query.query(params![to_sql(ino)?, to_sql(from)?, to_sql(to)?])?;
    while let Some(row) = rows.next()? {
        if !f(block_of(raw(row)?)?)? {
            break;
        }
    }
    Ok(())
}

/// The blocks that overlap `from..to`, see `scan`.
fn fetch<'a>(conn: &Connection, ino: Ino, from: u64, to: u64) -> Result<Vec<WorkingBlock<'a>>> {
    let mut found = Vec::new();
    scan(conn, ino, from, to, |block| {
        found.push(block);
        Ok(true)
    })?;
    Ok(found)
}

/// The blocks that overlap `from..to`, as `fetch` gives them, except the rows that `from..to`
/// covers whole: their ids come first, and no block is kept for them. A cut erases those rows and
/// changes none, so a cut of many blocks holds an id for each one, not a block.
fn fetch_cut<'a>(
    conn: &Connection,
    ino: Ino,
    from: u64,
    to: u64,
) -> Result<(Vec<i64>, Vec<WorkingBlock<'a>>)> {
    let mut covered = Vec::new();
    let mut found = Vec::new();
    scan(conn, ino, from, to, |block| {
        match block.id {
            Some(id) if block.first_byte >= from && block.last_byte < to => covered.push(id),
            _ => found.push(block),
        }
        Ok(true)
    })?;
    Ok((covered, found))
}

fn open_blob(conn: &Connection, row: i64, read_only: bool) -> rusqlite::Result<Blob<'_>> {
    conn.blob_open(MAIN_DB, "block", "data", row, read_only)
}

/// Appends the `len` bytes of `ino` from `offset` to `out`, which lie within the file. The blocks
/// that overlap the range are put in order, clipped to it, and read into `out` in place: zeros
/// fill where no block is.
fn read(conn: &Connection, ino: Ino, offset: u64, len: u64, out: &mut Vec<u8>) -> Result<()> {
    if len == 0 {
        return Ok(());
    }
    let Some(last) = offset.checked_add(len).map(|end| end - 1) else {
        return refuse(libc::EINVAL);
    };
    let found = fetch(conn, ino, offset, last + 1)?;
    let sequence = Sequence::new(found).resolved()?.clip(offset, last)?;
    let start = out.len();
    out.resize(start + index(len)?, 0);
    let mut reader = Reader::new(conn);
    sequence.concrete_data_into(&mut reader, offset, last, &mut out[start..])
}

/// Overwrites stored bytes where they lie, see `blocks::Plan::InPlace`.
fn write_in_place(conn: &Connection, parts: &[InPlace<'_>]) -> Result<()> {
    for part in parts {
        open_blob(conn, part.row, false)?.write_all_at(part.data, index(part.offset)?)?;
    }
    Ok(())
}

/// What a trimmed row keeps of its data, for its new range.
enum Trimmed {
    /// Nothing: the row is null, and stays null.
    Keep,
    /// `len` bytes of the row's own data from `offset`. A row that is short of its range stays
    /// short, as it was: `check` names it, and the bytes past its data stay zeros.
    Substr { offset: u64, len: u64 },
}

/// The bytes a new block stores: the bytes of a write as they are, nothing for zeros (null), and
/// for a stored range the bytes its row holds from it, read before any row changes. A row that is
/// short of its range gives a short block, with no zeros past its data: `check` reports it, as
/// it reported the row it came from.
fn inserted_bytes<'a>(
    block: &WorkingBlock<'a>,
    reader: &mut Reader<'_>,
) -> Result<Option<Cow<'a, [u8]>>> {
    Ok(match block.source.kind() {
        Kind::Bytes(bytes) => Some(Cow::Borrowed(bytes)),
        Kind::Zeros => None,
        Kind::Stored { row, offset, held } => {
            let len = held.min(block.last_byte - block.first_byte + 1);
            let mut v = vec![0; index(len)?];
            SqliteDataSource::new(row, offset, len, len).read_into(reader, &mut v)?;
            Some(Cow::Owned(v))
        }
    })
}

/// What a trimmed row keeps of its data. A row only ever keeps its own bytes: new bytes are
/// never bound to a row that has one.
fn trimmed(block: &WorkingBlock<'_>) -> Result<Trimmed> {
    let size = block.last_byte - block.first_byte + 1;
    Ok(match block.source.kind() {
        Kind::Zeros => Trimmed::Keep,
        Kind::Stored { offset, held, .. } => Trimmed::Substr {
            offset,
            len: held.min(size),
        },
        Kind::Bytes(_) => return refuse(libc::EIO),
    })
}

/// Makes the rows of `ino` match `changes`, see `blocks::Change`. Everything the changes store
/// is read first, while the rows are as they were: a tail is read from the row it is cut from.
fn apply(conn: &Connection, ino: Ino, changes: &[Change<'_>]) -> Result<()> {
    let mut inserts = Vec::new();
    let mut trims = Vec::new();
    let mut deletes = Vec::new();
    {
        let mut reader = Reader::new(conn);
        for change in changes {
            match change {
                Change::Insert(block) => inserts.push((
                    block.first_byte,
                    block.last_byte,
                    inserted_bytes(block, &mut reader)?,
                )),
                Change::Trim { row, block } => {
                    trims.push((*row, block.first_byte, block.last_byte, trimmed(block)?))
                }
                Change::Delete(row) => deletes.push(*row),
                Change::Deletes(rows) => deletes.extend(rows.iter().copied()),
            }
        }
    }
    for row in deletes {
        conn.prepare_cached("delete from block where id = ?")?
            .execute([row])?;
    }
    for (row, first, last, data) in trims {
        let (first, last) = (to_sql(first)?, to_sql(last)?);
        match data {
            Trimmed::Keep => {
                conn.prepare_cached("update block set first_byte = ?, last_byte = ? where id = ?")?
                    .execute(params![first, last, row])?;
            }
            Trimmed::Substr { offset, len } => {
                conn.prepare_cached(
                    "update block set first_byte = ?, last_byte = ?, \
                     data = substr(data, ?, ?) where id = ?",
                )?
                .execute(params![
                    first,
                    last,
                    to_sql(offset + 1)?,
                    to_sql(len)?,
                    row
                ])?;
            }
        }
    }
    for (first, last, data) in inserts {
        conn.prepare_cached(
            "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, ?)",
        )?
        .execute(params![
            to_sql(ino)?,
            to_sql(first)?,
            to_sql(last)?,
            data.as_deref()
        ])?;
    }
    Ok(())
}

/// Applies a plan to `ino`.
fn store(conn: &Connection, ino: Ino, plan: Plan<'_>) -> Result<()> {
    match plan {
        Plan::InPlace { parts, .. } => write_in_place(conn, &parts),
        Plan::Blocks { changes, .. } => apply(conn, ino, &changes),
    }
}

/// Plans a write of `data` at `offset` to `ino`, whose size is `size`.
fn plan_write<'a>(
    conn: &Connection,
    ino: Ino,
    size: u64,
    offset: u64,
    data: &'a [u8],
) -> Result<Plan<'a>> {
    blocks::plan_write(size, offset, data, |from, to| fetch(conn, ino, from, to))
}

/// Writes `data` at `offset` and updates the size. The caller checks the limits and saves the
/// inode.
pub fn write(conn: &Connection, inode: &mut Inode, offset: u64, data: &[u8]) -> Result<()> {
    let plan = plan_write(conn, inode.ino, inode.size, offset, data)?;
    store(conn, inode.ino, plan)?;
    inode.size = inode.size.max(offset + data.len() as u64);
    Ok(())
}

/// Plans a change of size to `size`. A shrink cuts what lies past it, and a growth changes no
/// block. The plan is made under the writer's lock, see `resize`.
pub(super) fn plan_resize(conn: &Connection, ino: Ino, size: u64) -> Result<Plan<'static>> {
    let current = Inode::load_row(conn, ino)?.size;
    // A size past the largest file is refused by `resize`, which runs in the same change.
    if size >= current || size > MAX_SIZE {
        return Ok(Plan::Blocks {
            reserve: 0,
            changes: Vec::new(),
        });
    }
    let (covered, existing) = fetch_cut(conn, ino, size, MAX_SIZE)?;
    blocks::plan_cut(&existing, covered, size, MAX_SIZE)
}

/// Changes the size as `plan` was made for it. The caller saves the inode.
pub(super) fn resize(
    conn: &Connection,
    inode: &mut Inode,
    plan: Plan<'_>,
    size: u64,
) -> Result<()> {
    if size > MAX_SIZE {
        return refuse(libc::EFBIG);
    }
    store(conn, inode.ino, plan)?;
    inode.size = size;
    Ok(())
}

/// Erases one batch of the blocks of a file without a name, see `ERASE_BLOCKS` and
/// `ERASE_BYTES`. Returns true when blocks may be left. The triggers of `schema` take
/// the bytes they held out of the row of the file, in the same transaction.
pub(super) fn erase(conn: &Connection, ino: Ino) -> Result<bool> {
    let batch: Vec<(i64, i64)> = conn
        .prepare_cached("select id, ifnull(length(data), 0) from block where inode_id = ? limit ?")?
        .query_map(params![to_sql(ino)?, ERASE_BLOCKS], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut erased = 0usize;
    let mut bytes = 0i64;
    for &(row, len) in &batch {
        if erased > 0 && bytes + len > ERASE_BYTES {
            break;
        }
        conn.prepare_cached("delete from block where id = ?")?
            .execute([row])?;
        erased += 1;
        bytes += len;
    }
    Ok(erased < batch.len() || batch.len() as i64 == ERASE_BLOCKS)
}

/// The whole content of a small file, such as the target of a symlink.
pub fn read_all(conn: &Connection, inode: &Inode) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(index(inode.size)?);
    read(conn, inode.ino, 0, inode.size, &mut buf)?;
    Ok(buf)
}

/// Loads an inode that must be a regular file.
fn load_file(conn: &Connection, ino: Ino) -> Result<Inode> {
    let inode = Inode::load_row(conn, ino)?;
    if inode.is_dir() {
        return refuse(libc::EISDIR);
    }
    if inode.is_file() {
        Ok(inode)
    } else {
        refuse(libc::EINVAL)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seek {
    Data,
    Hole,
}

impl Store {
    /// Reads at most `len` bytes into `buf`, which ends up with what was read.
    pub fn read_file(&self, ino: Ino, offset: u64, len: usize, buf: &mut Vec<u8>) -> Result<()> {
        let buf = RefCell::new(buf);
        self.view(ino, |conn| {
            let mut buf = buf.borrow_mut();
            let inode = load_file(conn, ino)?;
            let len = (len as u64).min(inode.size.saturating_sub(offset));
            buf.clear();
            read(conn, ino, offset, len, &mut buf)
        })
    }

    /// `drop_suid` is set when the writer has no right to keep the setuid bit.
    pub fn write_file(&self, ino: Ino, offset: u64, data: &[u8], drop_suid: bool) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        if offset
            .checked_add(data.len() as u64)
            .is_none_or(|end| end > MAX_SIZE)
        {
            return refuse(libc::EFBIG);
        }
        let end = offset + data.len() as u64;
        // The plan is made once, under the writer's lock, and applied in the same change.
        let plan = RefCell::new(None);
        self.mutate_with(
            |conn| {
                let size = Inode::load_row(conn, ino)?.size;
                let made = plan_write(conn, ino, size, offset, data)?;
                let reserve = made.reserve();
                *plan.borrow_mut() = Some(made);
                Ok(reserve)
            },
            |tx| {
                let mut inode = load_file(tx.conn, ino)?;
                inode.ensure_not_damaged()?;
                let Some(made) = plan.take() else {
                    return refuse(libc::EIO);
                };
                store(tx.conn, ino, made)?;
                inode.size = inode.size.max(end);
                Inode::ensure_allocated_after(tx.conn, ino)?;
                inode.drop_privileges(tx.conn, drop_suid)?;
                inode.mtime = now();
                inode.ctime = inode.mtime;
                inode.save(tx)
            },
        )
    }

    /// Extends, punches or zeroes a range. A punch or a zeroing reserves the room for the
    /// blocks it cuts, which are rewritten; extending reserves none.
    pub fn fallocate(&self, ino: Ino, mode: i32, offset: u64, len: u64) -> Result<()> {
        let keep = mode & libc::FALLOC_FL_KEEP_SIZE != 0;
        let zero = match mode & !libc::FALLOC_FL_KEEP_SIZE {
            // Extending a file rewrites no block, so it needs no room.
            0 => false,
            libc::FALLOC_FL_PUNCH_HOLE if keep => true,
            libc::FALLOC_FL_ZERO_RANGE => true,
            _ => return refuse(libc::EOPNOTSUPP),
        };
        if len == 0 {
            return refuse(libc::EINVAL);
        }
        let Some(end) = offset.checked_add(len).filter(|&end| end <= MAX_SIZE) else {
            return refuse(libc::EFBIG);
        };
        let plan = RefCell::new(None);
        self.mutate_with(
            |conn| {
                let made = if zero {
                    let (covered, existing) = fetch_cut(conn, ino, offset, end)?;
                    blocks::plan_cut(&existing, covered, offset, end)?
                } else {
                    Plan::Blocks {
                        reserve: 0,
                        changes: Vec::new(),
                    }
                };
                let reserve = made.reserve();
                *plan.borrow_mut() = Some(made);
                Ok(reserve)
            },
            |tx| {
                let mut inode = load_file(tx.conn, ino)?;
                inode.ensure_not_damaged()?;
                if zero {
                    let Some(made) = plan.take() else {
                        return refuse(libc::EIO);
                    };
                    store(tx.conn, ino, made)?;
                    Inode::ensure_allocated_after(tx.conn, ino)?;
                }
                if !keep {
                    inode.size = inode.size.max(end);
                }
                inode.drop_privileges(tx.conn, true)?;
                inode.mtime = now();
                inode.ctime = inode.mtime;
                inode.save(tx)
            },
        )
    }

    /// Finds the next data or hole. The end of the file is a hole.
    pub fn seek(&self, ino: Ino, offset: u64, what: Seek) -> Result<u64> {
        self.view(ino, |conn| {
            let inode = load_file(conn, ino)?;
            if offset >= inode.size {
                return refuse(libc::ENXIO);
            }
            if what == Seek::Data {
                // The first block that ends after `offset` holds the next data.
                let mut found = None;
                scan(conn, ino, offset, MAX_SIZE, |block| {
                    found = Some(block.first_byte.max(offset));
                    Ok(false)
                })?;
                return match found {
                    Some(found) => Ok(found),
                    None => refuse(libc::ENXIO),
                };
            }
            // A hole starts where the blocks from `offset` on stop being contiguous.
            let mut end = offset;
            scan(conn, ino, offset, MAX_SIZE, |block| {
                if block.first_byte > end {
                    return Ok(false);
                }
                end = end.max(block.last_byte + 1);
                Ok(true)
            })?;
            Ok(end.min(inode.size))
        })
    }

    /// Copies between files, or within one. Returns how much was copied, which
    /// is less than `len` at the end of the source.
    pub fn copy(&self, from: Ino, mut at: u64, to: Ino, mut dest: u64, len: u64) -> Result<u64> {
        // The end is that of before the copy, which may extend its own source.
        let len = len.min(self.getattr(from)?.size.saturating_sub(at));
        let mut buf = Vec::new();
        let mut copied = 0;
        while copied < len {
            self.read_file(
                from,
                at,
                (len - copied).min(BLOCK_SIZE as u64) as usize,
                &mut buf,
            )?;
            if buf.is_empty() {
                break;
            }
            self.write_file(to, dest, &buf, true)?;
            let n = buf.len() as u64;
            copied += n;
            at += n;
            dest += n;
        }
        Ok(copied)
    }
}

#[cfg(test)]
thread_local! {
    /// Searches of the block table made by this thread, see `scan`: a test counts them.
    static SEARCHES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use crate::store::{New, Options, ROOT, Store, create};

    use super::SEARCHES;

    /// A write at the end of a file is an insert: no search of the block table, for
    /// the blocks it would cut, and none for the blocks it would overwrite.
    #[test]
    fn an_append_searches_no_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("image");
        create(&path, 0o755, 0, 0).unwrap();
        let store = Store::open(&path, Options::default()).unwrap();
        let file = New {
            mode: libc::S_IFREG | 0o644,
            ..New::default()
        };
        let ino = store.create(ROOT, b"f", &file).unwrap().ino;
        store.write_file(ino, 0, &[1; 4096], false).unwrap();
        store.sync().unwrap();
        let before = SEARCHES.with(|s| s.get());
        for i in 1..=8 {
            store.write_file(ino, 4096 * i, &[2; 4096], false).unwrap();
        }
        let searches = SEARCHES.with(|s| s.get()) - before;
        assert_eq!(
            searches, 0,
            "appends searched the block table {searches} times"
        );
        store.close().unwrap();
    }
}
