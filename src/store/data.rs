//! The content of files.
//!
//! See `schema` for the blocks. A file is cut in pieces of `CHUNK` bytes. The piece
//! at index `i` is the block whose `first_byte` is `i * CHUNK`, and whose `last_byte`
//! is the last byte of that piece. Its data may be shorter than the piece, and what
//! is missing reads as zeros. The invariant to keep in mind: nothing lies past the
//! end of the file, neither a block entirely past it nor data past its size.
//! Growing a file is then only a matter of changing its size.

use rusqlite::blob::Blob;
use rusqlite::{Connection, MAIN_DB, OptionalExtension, params};

use super::error::{Error, Result, refuse};
use super::inode::{Inode, now};
use super::{CHUNK, Ino, MAX_SIZE, Store};

const CHUNK64: u64 = CHUNK as u64;
/// Largest piece copied at once by `copy`.
const COPY: usize = 1 << 20;
/// The index of the last piece a file can have.
const LAST: u64 = MAX_SIZE / CHUNK64 - 1;

/// Where the piece at `index` starts.
fn start(index: u64) -> i64 {
    (index * CHUNK64) as i64
}

/// The block of the piece at `index`, and its length: zero when its data is null.
fn find(conn: &Connection, ino: Ino, index: u64) -> Result<Option<(i64, usize)>> {
    let found = conn
        .prepare_cached(
            "select id, ifnull(length(data), 0) from block where inode_id = ? and first_byte = ?",
        )?
        .query_row(params![ino as i64, start(index)], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? as usize))
        })
        .optional()?;
    Ok(found)
}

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
    u64::try_from(now).map_err(|_| {
        Error::Image(format!(
            "inode {ino} has {} bytes allocated, and a change of {delta} bytes makes it negative: the image is damaged",
            now.wrapping_sub(delta)
        ))
    })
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

/// Stores the data of a piece: in its block when it has one, with the length it
/// had (`row`), in a new block otherwise. Returns how many bytes the piece holds
/// more than before.
fn store(
    conn: &Connection,
    ino: Ino,
    index: u64,
    row: Option<(i64, usize)>,
    data: &[u8],
) -> Result<i64> {
    let before = match row {
        Some((row, len)) => {
            conn.prepare_cached("update block set data = ? where id = ?")?
                .execute(params![data, row])?;
            len
        }
        None => {
            conn.prepare_cached(
                "insert into block (inode_id, first_byte, last_byte, data) values (?, ?, ?, ?)",
            )?
            .execute(params![
                ino as i64,
                start(index),
                start(index) + CHUNK as i64 - 1,
                data
            ])?;
            0
        }
    };
    Ok(data.len() as i64 - before as i64)
}

fn open_blob(conn: &Connection, row: i64, read_only: bool) -> rusqlite::Result<Blob<'_>> {
    conn.blob_open(MAIN_DB, "block", "data", row, read_only)
}

/// Calls `f` with the row, the index and the length of the data of each piece of
/// `ino` from index `first` to `last`, in order, until `f` returns false.
fn scan(
    conn: &Connection,
    ino: Ino,
    first: u64,
    last: u64,
    mut f: impl FnMut(i64, u64, usize) -> Result<bool>,
) -> Result<()> {
    let mut query = conn.prepare_cached(
        "select id, first_byte, ifnull(length(data), 0) from block \
         where inode_id = ? and first_byte between ? and ? order by first_byte",
    )?;
    let mut rows = query.query(params![ino as i64, start(first), start(last)])?;
    while let Some(row) = rows.next()? {
        let at = row.get::<_, i64>(1)? as u64 / CHUNK64;
        if !f(row.get(0)?, at, row.get::<_, i64>(2)? as usize)? {
            break;
        }
    }
    Ok(())
}

/// Fills `buf`, which must be zeroed and lie within the file, from `offset`.
fn read(conn: &Connection, ino: Ino, offset: u64, buf: &mut [u8]) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let end = offset + buf.len() as u64;
    let mut blob: Option<Blob<'_>> = None;
    scan(
        conn,
        ino,
        offset / CHUNK64,
        (end - 1) / CHUNK64,
        |row, index, len| {
            if len == 0 {
                return Ok(true);
            }
            let blob = match &mut blob {
                Some(blob) => {
                    blob.reopen(row)?;
                    blob
                }
                none => none.insert(open_blob(conn, row, true)?),
            };
            let piece = index * CHUNK64;
            let from = piece.max(offset);
            let to = (piece + len as u64).min(end);
            if from < to {
                let target = &mut buf[(from - offset) as usize..(to - offset) as usize];
                blob.read_at_exact(target, (from - piece) as usize)?;
            }
            Ok(true)
        },
    )
}

/// Writes at `offset` and updates the size. The caller checks the limits and
/// saves the inode.
pub fn write(conn: &Connection, inode: &mut Inode, offset: u64, mut data: &[u8]) -> Result<()> {
    let ino = inode.ino;
    let known = inode.size.div_ceil(CHUNK64);
    let end = offset + data.len() as u64;
    let mut at = offset;
    while !data.is_empty() {
        let index = at / CHUNK64;
        let from = (at % CHUNK64) as usize;
        let (part, rest) = data.split_at(data.len().min(CHUNK - from));
        let to = from + part.len();
        // Nothing lies past the end, so a piece past the old end has no block.
        let old = if index < known {
            find(conn, ino, index)?
        } else {
            None
        };
        let delta = match old {
            None if from == 0 => store(conn, ino, index, None, part)?,
            None => {
                let mut whole = vec![0; to];
                whole[from..].copy_from_slice(part);
                store(conn, ino, index, None, &whole)?
            }
            Some((row, len)) if from == 0 && to >= len => {
                store(conn, ino, index, Some((row, len)), part)?
            }
            Some((row, len)) if to <= len => {
                open_blob(conn, row, false)?.write_all_at(part, from)?;
                0
            }
            Some((row, len)) => {
                // The piece grows, and most likely not for the last time: take
                // some advance, so that a file made of many small appends is not
                // rewritten each time.
                let grown = to.next_power_of_two().clamp(4096, CHUNK);
                let mut whole = vec![0; grown];
                if len > 0 {
                    open_blob(conn, row, true)?.read_at_exact(&mut whole[..len], 0)?;
                }
                whole[from..to].copy_from_slice(part);
                store(conn, ino, index, Some((row, len)), &whole)?
            }
        };
        held(conn, inode, delta)?;
        at += part.len() as u64;
        data = rest;
    }
    inode.size = inode.size.max(end);
    Ok(())
}

/// Removes the pieces from `first` to `last`, included.
fn remove(conn: &Connection, inode: &mut Inode, first: u64, last: u64) -> Result<()> {
    let bytes: i64 = conn
        .prepare_cached(
            "select ifnull(sum(length(data)), 0) from block where inode_id = ? and first_byte between ? and ?",
        )?
        .query_row(
            params![inode.ino as i64, start(first), start(last)],
            |r| r.get(0),
        )?;
    conn.prepare_cached("delete from block where inode_id = ? and first_byte between ? and ?")?
        .execute(params![inode.ino as i64, start(first), start(last)])?;
    held(conn, inode, -bytes)
}

/// Zeroes bytes `from..to` of one piece, and gives back what space it can.
fn clear(conn: &Connection, inode: &mut Inode, index: u64, from: usize, to: usize) -> Result<()> {
    let Some((row, len)) = find(conn, inode.ino, index)? else {
        return Ok(());
    };
    if from >= len {
        return Ok(());
    }
    if to < len {
        // The length does not change: the bytes are zeroed in place.
        open_blob(conn, row, false)?.write_all_at(&vec![0; to - from], from)?;
    } else if from == 0 {
        remove(conn, inode, index, index)?;
    } else {
        conn.prepare_cached("update block set data = substr(data, 1, ?) where id = ?")?
            .execute(params![from as i64, row])?;
        held(conn, inode, from as i64 - len as i64)?;
    }
    Ok(())
}

/// Makes a hole.
fn punch(conn: &Connection, inode: &mut Inode, from: u64, to: u64) -> Result<()> {
    // Nothing exists past the end, not even the rest of the last piece.
    let to = if to >= inode.size {
        inode.size.next_multiple_of(CHUNK64)
    } else {
        to
    };
    if from >= to {
        return Ok(());
    }
    let (first, start) = (from / CHUNK64, (from % CHUNK64) as usize);
    let (last, end) = (to / CHUNK64, (to % CHUNK64) as usize);
    if first == last {
        return clear(conn, inode, first, start, end);
    }
    let mut whole = first;
    if start > 0 {
        clear(conn, inode, first, start, CHUNK)?;
        whole += 1;
    }
    if whole < last {
        remove(conn, inode, whole, last - 1)?;
    }
    if end > 0 {
        clear(conn, inode, last, 0, end)?;
    }
    Ok(())
}

/// Changes the size. The caller saves the inode.
pub fn resize(conn: &Connection, inode: &mut Inode, size: u64) -> Result<()> {
    if size > MAX_SIZE {
        return refuse(libc::EFBIG);
    }
    if size < inode.size {
        punch(conn, inode, size, inode.size)?;
    }
    inode.size = size;
    Ok(())
}

/// Erases up to `limit` blocks of a file, and returns how many it erased. The bytes
/// they held leave the row of the file, in the same transaction.
pub(super) fn erase(conn: &Connection, ino: Ino, limit: i64) -> Result<usize> {
    let (erased, bytes) = {
        let mut query = conn.prepare_cached(
            "delete from block where id in (select id from block where inode_id = ? limit ?) \
             returning ifnull(length(data), 0)",
        )?;
        let mut rows = query.query(params![ino as i64, limit])?;
        let (mut erased, mut bytes) = (0, 0i64);
        while let Some(row) = rows.next()? {
            erased += 1;
            bytes += row.get::<_, i64>(0)?;
        }
        (erased, bytes)
    };
    if bytes != 0 {
        // The row goes away with its file, once its last block is erased. A damaged
        // value must not stop the erasure: the file would be queued again at every
        // start, and the store would stop at every mount. So it saturates at zero.
        conn.prepare_cached("update inode set allocated = max(allocated - ?, 0) where id = ?")?
            .execute(params![bytes, ino as i64])?;
    }
    Ok(erased)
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
        self.mutate(data.len() as u64, |tx| {
            let mut inode = load_file(tx.conn, ino)?;
            write(tx.conn, &mut inode, offset, data)?;
            inode.drop_privileges(tx.conn, drop_suid)?;
            inode.mtime = now();
            inode.ctime = inode.mtime;
            inode.save(tx)
        })
    }

    /// Extends, punches or zeroes a range. Does not reserve space.
    pub fn fallocate(&self, ino: Ino, mode: i32, offset: u64, len: u64) -> Result<()> {
        let keep = mode & libc::FALLOC_FL_KEEP_SIZE != 0;
        let zero = match mode & !libc::FALLOC_FL_KEEP_SIZE {
            // Space is not set aside: rewriting a piece needs new space in the
            // log anyway, so no reservation would hold.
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
        self.mutate(0, |tx| {
            let mut inode = load_file(tx.conn, ino)?;
            if zero {
                punch(tx.conn, &mut inode, offset, end)?;
            }
            if !keep {
                inode.size = inode.size.max(end);
            }
            inode.drop_privileges(tx.conn, true)?;
            inode.mtime = now();
            inode.ctime = inode.mtime;
            inode.save(tx)
        })
    }

    /// Finds the next data or hole. The end of the file is a hole.
    pub fn seek(&self, ino: Ino, offset: u64, what: Seek) -> Result<u64> {
        self.view(ino, |conn| {
            let inode = load_file(conn, ino)?;
            if offset >= inode.size {
                return refuse(libc::ENXIO);
            }
            let index = offset / CHUNK64;
            if what == Seek::Data {
                let mut found = None;
                scan(conn, ino, index, LAST, |_, at, _| {
                    found = Some(at);
                    Ok(false)
                })?;
                return match found {
                    Some(found) => Ok(offset.max(found * CHUNK64)),
                    None => refuse(libc::ENXIO),
                };
            }
            let mut end = index;
            scan(conn, ino, index, LAST, |_, at, _| {
                if at != end {
                    return Ok(false);
                }
                end += 1;
                Ok(true)
            })?;
            Ok((end * CHUNK64).max(offset).min(inode.size))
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
            self.read_file(from, at, (len - copied).min(COPY as u64) as usize, &mut buf)?;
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
