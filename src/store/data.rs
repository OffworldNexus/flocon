//! The content of files.
//!
//! See `schema` for the blocks. A write is stored as it came: one block whose
//! `first_byte` and `last_byte` are the range it covers, cut only above
//! `BLOCK_SIZE`, as the engine before the rewrite stored it. A write over bytes that
//! blocks already hold, in one run of data, changes those bytes where they lie: it
//! writes into the blocks with SQLite's incremental blob I/O, in the same transaction,
//! so no block is added, cut or trimmed, and the bytes held do not change. That needs
//! the blocks to hold their whole range: `covering` checks it, and a write that does
//! not meet it is cut as any other change. Blocks of one file never overlap: a change
//! that covers part of a block trims it, and one that lies inside a block splits it in
//! two. The data of a block is exactly its range, or null, which is zeros: zeros are
//! not overwritten in place, they are cut like any other change. A range with no block
//! is a hole. Nothing lies past the end of the file: no block reaches past `size`, so
//! growing a file is only a matter of changing its size, and an append runs no search.
//! A damaged image may have a block past `size`: `check` reports it, and reads give the
//! row written last where blocks overlap. No block is longer than `BLOCK_SIZE`, so a
//! block that covers a byte starts at most `BLOCK_SIZE - 1` bytes before it: every
//! search looks that far back, and no further. A block that starts before byte 0 is
//! damage, and a search never returns it.

use rusqlite::blob::Blob;
use rusqlite::{Connection, MAIN_DB, params};

use super::error::{Error, Result, refuse};
use super::inode::{Inode, now};
use super::{BLOCK_SIZE, Ino, MAX_SIZE, Store};

/// Blocks erased in one transaction at most, and the bytes they hold at most. A block
/// longer than the bytes left in the batch waits for the next one, unless it is the
/// first: then it is erased alone. Other operations wait for the transaction, and the
/// bytes bound what it writes to the log: 128 blocks of 64 KiB held 8 MiB.
pub(super) const ERASE_BLOCKS: i64 = 128;
pub(super) const ERASE_BYTES: i64 = 8 << 20;

/// Adds `delta` bytes to the allocation in the row of `ino`, and returns the new
/// allocation. A row that would go negative is damage: the blocks hold fewer bytes
/// than the row counts. It is an error, not a panic, and the caller's change is then
/// not committed: an error of this kind stops the store, see `Store::watch`.
fn add_allocated(conn: &Connection, ino: Ino, delta: i64) -> Result<u64> {
    let now: i64 = conn
        .prepare_cached(
            "update inode set allocated = allocated + ? where id = ? returning allocated",
        )?
        .query_row(params![delta, ino as i64], |r| r.get(0))?;
    // A row that was negative before the change is damage too: a change that adds bytes
    // to it must not hide that by making it positive.
    let before = now.wrapping_sub(delta);
    if now < 0 || before < 0 {
        return Err(Error::Image(format!(
            "inode {ino} has {before} bytes allocated, and a change of {delta} bytes makes it {now}: the image is damaged"
        )));
    }
    Ok(now as u64)
}

/// Changes the bytes that the blocks of `inode` hold by `delta`, in its row and in
/// `inode`. Every change of the blocks calls it in the same transaction, so that the
/// row is the sum of the lengths of the blocks: `check` compares the two.
fn held(conn: &Connection, inode: &mut Inode, delta: i64) -> Result<()> {
    if delta != 0 {
        inode.alloc = add_allocated(conn, inode.ino, delta)?;
    }
    Ok(())
}

/// Calls `f` with the row, the first and the last byte, and the bytes held, of each
/// block of `ino` that overlaps `from..to`, in order, until `f` returns false.
fn scan(
    conn: &Connection,
    ino: Ino,
    from: u64,
    to: u64,
    mut f: impl FnMut(i64, u64, u64, usize) -> Result<bool>,
) -> Result<()> {
    if from >= to {
        return Ok(());
    }
    #[cfg(test)]
    SEARCHES.with(|s| s.set(s.get() + 1));
    // A block that covers `from` starts at most `BLOCK_SIZE - 1` bytes before it, so the
    // window starts there. The window never reaches below byte 0: a block that starts
    // before it is damage, and is not returned.
    let window = from.saturating_sub(BLOCK_SIZE as u64 - 1);
    let mut query = conn.prepare_cached(
        "select id, first_byte, last_byte, ifnull(length(data), 0) from block \
         where inode_id = ? and first_byte between ? and ? and last_byte >= ? \
         order by first_byte",
    )?;
    let mut rows = query.query(params![
        ino as i64,
        window as i64,
        (to - 1) as i64,
        from as i64
    ])?;
    while let Some(row) = rows.next()? {
        let first = row.get::<_, i64>(1)? as u64;
        let last = row.get::<_, i64>(2)? as u64;
        if !f(row.get(0)?, first, last, row.get::<_, i64>(3)? as usize)? {
            break;
        }
    }
    Ok(())
}

fn open_blob(conn: &Connection, row: i64, read_only: bool) -> rusqlite::Result<Blob<'_>> {
    conn.blob_open(MAIN_DB, "block", "data", row, read_only)
}

/// Fills `buf`, which must be zeroed and lie within the file, from `offset`.
fn read(conn: &Connection, ino: Ino, offset: u64, buf: &mut [u8]) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let end = offset + buf.len() as u64;
    // Blocks of a sound image do not overlap. A damaged image may have them, and then
    // the row written last wins, in id order: a write is never hidden under older damage.
    let mut found = Vec::new();
    scan(conn, ino, offset, end, |row, first, _, len| {
        if len > 0 {
            found.push((row, first, len));
        }
        Ok(true)
    })?;
    found.sort_unstable();
    let mut blob: Option<Blob<'_>> = None;
    for (row, first, len) in found {
        let blob = match &mut blob {
            Some(blob) => {
                blob.reopen(row)?;
                blob
            }
            none => none.insert(open_blob(conn, row, true)?),
        };
        let from = first.max(offset);
        let to = (first + len as u64).min(end);
        if from < to {
            let target = &mut buf[(from - offset) as usize..(to - offset) as usize];
            blob.read_at_exact(target, (from - first) as usize)?;
        }
    }
    Ok(())
}

/// Bytes of the blocks that a write of `from..to` cuts. A block the write covers in
/// part is rewritten in what is left of it, which needs room; a block it covers
/// whole is removed, and needs none.
pub(super) fn cut_bytes(conn: &Connection, ino: Ino, from: u64, to: u64) -> Result<u64> {
    let mut bytes = 0;
    scan(conn, ino, from, to, |_, first, last, len| {
        if first < from || last >= to {
            bytes += len as u64;
        }
        Ok(true)
    })?;
    Ok(bytes)
}

/// The blocks that hold all of `from..to`, in order, as (row, first byte, last byte),
/// when they hold data and lie end to end: then a write changes their bytes where they
/// lie. None otherwise, and the write is cut as any other change: a byte with no block,
/// a block of zeros, and blocks that overlap are not overwritten in place.
fn covering(
    conn: &Connection,
    ino: Ino,
    from: u64,
    to: u64,
) -> Result<Option<Vec<(i64, u64, u64)>>> {
    let mut found = Vec::new();
    scan(conn, ino, from, to, |row, first, last, len| {
        found.push((row, first, last, len));
        Ok(true)
    })?;
    let mut next = from;
    for (i, &(_, first, last, len)) in found.iter().enumerate() {
        // The first block must reach `from`; each one after must start where the last
        // one ends, so that no two blocks overlap and none is left out of the run.
        let starts = if i == 0 { first <= from } else { first == next };
        if !starts || last < next || len == 0 || len as u64 != last - first + 1 {
            return Ok(None);
        }
        next = last + 1;
    }
    if found.is_empty() || next < to {
        return Ok(None);
    }
    Ok(Some(
        found
            .into_iter()
            .map(|(row, first, last, _)| (row, first, last))
            .collect(),
    ))
}

/// Takes the bytes `from..to` away from the blocks of `inode`: a block they cover is
/// removed, a block they cut is trimmed, and a block they lie inside is split in two.
/// The bytes held change in the row and in `inode`, in the same transaction.
fn carve(conn: &Connection, inode: &mut Inode, from: u64, to: u64) -> Result<()> {
    let mut found = Vec::new();
    scan(conn, inode.ino, from, to, |row, first, last, len| {
        found.push((row, first, last, len));
        Ok(true)
    })?;
    let mut delta = 0i64;
    for (row, first, last, len) in found {
        let keeps_start = first < from;
        let keeps_end = last >= to;
        let now = match (keeps_start, keeps_end) {
            (false, false) => {
                conn.prepare_cached("delete from block where id = ?")?
                    .execute([row])?;
                0
            }
            (true, false) => trim_end(conn, row, first, from)?,
            (false, true) => conn
                .prepare_cached(
                    "update block set first_byte = ?, data = substr(data, ?) where id = ? \
                     returning ifnull(length(data), 0)",
                )?
                .query_row(params![to as i64, (to - first + 1) as i64, row], |r| {
                    r.get::<_, i64>(0)
                })?,
            (true, true) => {
                // The part after `to` is copied into a block of its own before the
                // block is cut, so that the copy reads the bytes as they were.
                let after = conn
                    .prepare_cached(
                        "insert into block (inode_id, first_byte, last_byte, data) \
                         select inode_id, ?, last_byte, substr(data, ?) from block where id = ? \
                         returning ifnull(length(data), 0)",
                    )?
                    .query_row(params![to as i64, (to - first + 1) as i64, row], |r| {
                        r.get::<_, i64>(0)
                    })?;
                trim_end(conn, row, first, from)? + after
            }
        };
        delta += now - len as i64;
    }
    held(conn, inode, delta)
}

/// Keeps the bytes of a block that lie before `from`, and returns how many they are.
fn trim_end(conn: &Connection, row: i64, first: u64, from: u64) -> Result<i64> {
    Ok(conn
        .prepare_cached(
            "update block set last_byte = ?, data = substr(data, 1, ?) where id = ? \
             returning ifnull(length(data), 0)",
        )?
        .query_row(
            params![(from - 1) as i64, (from - first) as i64, row],
            |r| r.get(0),
        )?)
}

/// Writes at `offset` and updates the size. Over bytes that blocks hold in one run, it
/// changes them in place, see `covering`. Otherwise the blocks it covers are cut, and it
/// is stored in blocks of at most `BLOCK_SIZE`. The caller checks the limits and saves
/// the inode.
pub fn write(conn: &Connection, inode: &mut Inode, offset: u64, data: &[u8]) -> Result<()> {
    let end = offset + data.len() as u64;
    // At or past the end, no block is there to overwrite or to cut: a sound image has
    // none past `size` (`check` reports one that has). So an append runs no search.
    if offset < inode.size
        && let Some(blocks) = covering(conn, inode.ino, offset, end)?
    {
        for (row, first, last) in blocks {
            let from = first.max(offset);
            let to = (last + 1).min(end);
            let part = &data[(from - offset) as usize..(to - offset) as usize];
            open_blob(conn, row, false)?.write_all_at(part, (from - first) as usize)?;
        }
        // The blocks lie within the size already: nothing is past its end.
        inode.size = inode.size.max(end);
        return Ok(());
    }
    let mut at = offset;
    for part in data.chunks(BLOCK_SIZE) {
        let end = at + part.len() as u64;
        if at < inode.size {
            carve(conn, inode, at, end)?;
        }
        let len: i64 = conn
            .prepare_cached(
                "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, ?) \
                 returning ifnull(length(data), 0)",
            )?
            .query_row(
                params![inode.ino as i64, at as i64, (end - 1) as i64, part],
                |r| r.get(0),
            )?;
        held(conn, inode, len)?;
        at = end;
    }
    inode.size = inode.size.max(offset + data.len() as u64);
    Ok(())
}

/// Changes the size. The caller saves the inode.
pub fn resize(conn: &Connection, inode: &mut Inode, size: u64) -> Result<()> {
    if size > MAX_SIZE {
        return refuse(libc::EFBIG);
    }
    if size < inode.size {
        carve(conn, inode, size, MAX_SIZE)?;
    }
    inode.size = size;
    Ok(())
}

/// Erases one batch of the blocks of a file without a name, see `ERASE_BLOCKS` and
/// `ERASE_BYTES`. Returns true when blocks may be left. The bytes they held leave the
/// row of the file, in the same transaction.
pub(super) fn erase(conn: &Connection, ino: Ino) -> Result<bool> {
    let batch: Vec<(i64, i64)> = conn
        .prepare_cached("select id, ifnull(length(data), 0) from block where inode_id = ? limit ?")?
        .query_map(params![ino as i64, ERASE_BLOCKS], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    let (mut erased, mut bytes) = (0usize, 0i64);
    for &(row, len) in &batch {
        if erased > 0 && bytes + len > ERASE_BYTES {
            break;
        }
        conn.prepare_cached("delete from block where id = ?")?
            .execute([row])?;
        erased += 1;
        bytes += len;
    }
    if bytes != 0 {
        // The row goes away with its file, once its last block is erased. A damaged
        // value must not stop the erasure: the file would be queued again at every
        // start, and the store would stop at every mount. So it saturates at zero.
        conn.prepare_cached("update inode set allocated = max(allocated - ?, 0) where id = ?")?
            .execute(params![bytes, ino as i64])?;
    }
    Ok(erased < batch.len() || batch.len() as i64 == ERASE_BLOCKS)
}

/// The whole content of a small file, such as the target of a symlink.
pub fn read_all(conn: &Connection, inode: &Inode) -> Result<Vec<u8>> {
    let mut buf = vec![0; inode.size as usize];
    read(conn, inode.ino, 0, &mut buf)?;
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
        let buf = std::cell::RefCell::new(buf);
        self.view(ino, |conn| {
            let mut buf = buf.borrow_mut();
            let inode = load_file(conn, ino)?;
            let len = (len as u64).min(inode.size.saturating_sub(offset)) as usize;
            buf.clear();
            buf.resize(len, 0);
            read(conn, ino, offset, &mut buf)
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
        // The room is reserved for what is stored and for the blocks the write cuts,
        // which are rewritten: they are counted under the writer's lock. A write in
        // place cuts nothing, so it reserves for what it stores only.
        self.mutate_with(
            |conn| {
                // An append changes no block, see `write`: nothing lies past the end.
                if offset >= Inode::load_row(conn, ino)?.size {
                    return Ok(data.len() as u64);
                }
                if covering(conn, ino, offset, end)?.is_some() {
                    return Ok(data.len() as u64);
                }
                Ok(data.len() as u64 + cut_bytes(conn, ino, offset, end)?)
            },
            |tx| {
                let mut inode = load_file(tx.conn, ino)?;
                write(tx.conn, &mut inode, offset, data)?;
                inode.drop_privileges(tx.conn, drop_suid)?;
                inode.mtime = now();
                inode.ctime = inode.mtime;
                inode.save(tx)
            },
        )
    }

    /// Extends, punches or zeroes a range. A punch or a zeroing reserves the room
    /// for the blocks it cuts, which are rewritten; extending reserves none.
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
        // A block the range covers in part is rewritten in what is left of it, and
        // that needs room, as a write does; a block the range covers whole needs none.
        self.mutate_with(
            |conn| match zero {
                true => cut_bytes(conn, ino, offset, end),
                false => Ok(0),
            },
            |tx| {
                let mut inode = load_file(tx.conn, ino)?;
                if zero {
                    carve(tx.conn, &mut inode, offset, end)?;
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
                scan(conn, ino, offset, MAX_SIZE, |_, first, _, _| {
                    found = Some(first.max(offset));
                    Ok(false)
                })?;
                return match found {
                    Some(found) => Ok(found),
                    None => refuse(libc::ENXIO),
                };
            }
            // A hole starts where the blocks from `offset` on stop being contiguous.
            let mut end = offset;
            scan(conn, ino, offset, MAX_SIZE, |_, first, last, _| {
                if first > end {
                    return Ok(false);
                }
                end = end.max(last + 1);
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
