//! The content of files.
//!
//! See `schema` for how chunks are laid out. The invariant to keep in mind:
//! whatever a chunk holds past the end of the file is zeros, and there is no
//! chunk entirely past the end. Growing a file is then only a matter of changing
//! its size.

use rusqlite::blob::Blob;
use rusqlite::{Connection, MAIN_DB, OptionalExtension, params};

use super::error::{Result, refuse};
use super::inode::{Inode, now};
use super::{CHUNK, CHUNK_BITS, Ino, MAX_SIZE, Store};

const CHUNK64: u64 = CHUNK as u64;
/// Largest piece copied at once by `copy`.
const COPY: usize = 1 << 20;

/// Id of a chunk. Those of a file follow each other in the table.
fn id(ino: Ino, index: u64) -> i64 {
    (ino << CHUNK_BITS | index) as i64
}

/// Id of the last chunk a file can have.
fn last_id(ino: Ino) -> i64 {
    id(ino, (1 << CHUNK_BITS) - 1)
}

fn open_blob(conn: &Connection, id: i64, read_only: bool) -> rusqlite::Result<Blob<'_>> {
    conn.blob_open(MAIN_DB, "chunk", "data", id, read_only)
}

/// Fills `buf`, which must be zeroed and lie within the file, from `offset`.
fn read(conn: &Connection, ino: Ino, offset: u64, buf: &mut [u8]) -> Result<()> {
    if buf.is_empty() {
        return Ok(());
    }
    let end = offset + buf.len() as u64;
    let mut query =
        conn.prepare_cached("select id from chunk where id between ? and ? order by id")?;
    let mut rows = query.query([id(ino, offset / CHUNK64), id(ino, (end - 1) / CHUNK64)])?;
    let mut blob: Option<Blob<'_>> = None;
    while let Some(row) = rows.next()? {
        let chunk: i64 = row.get(0)?;
        let blob = match &mut blob {
            Some(blob) => {
                blob.reopen(chunk)?;
                blob
            }
            none => none.insert(open_blob(conn, chunk, true)?),
        };
        let start = (chunk as u64 & ((1 << CHUNK_BITS) - 1)) * CHUNK64;
        let from = start.max(offset);
        let to = (start + blob.len() as u64).min(end);
        if from < to {
            let target = &mut buf[(from - offset) as usize..(to - offset) as usize];
            blob.read_at_exact(target, (from - start) as usize)?;
        }
    }
    Ok(())
}

/// Length of a chunk, or `None` where there is a hole.
fn chunk_len(conn: &Connection, id: i64) -> Result<Option<usize>> {
    Ok(conn
        .prepare_cached("select length(data) from chunk where id = ?")?
        .query_row([id], |r| Ok(r.get::<_, u32>(0)? as usize))
        .optional()?)
}

fn put(conn: &Connection, id: i64, data: &[u8]) -> Result<()> {
    conn.prepare_cached(
        "insert into chunk values (?, ?) on conflict do update set data = excluded.data",
    )?
    .execute(params![id, data])?;
    Ok(())
}

/// Writes at `offset` and updates the size. The caller checks the limits and
/// saves the inode.
pub fn write(conn: &Connection, inode: &mut Inode, offset: u64, mut data: &[u8]) -> Result<()> {
    let known = inode.size.div_ceil(CHUNK64);
    let end = offset + data.len() as u64;
    let mut at = offset;
    while !data.is_empty() {
        let index = at / CHUNK64;
        let from = (at % CHUNK64) as usize;
        let (part, rest) = data.split_at(data.len().min(CHUNK - from));
        let to = from + part.len();
        let id = id(inode.ino, index);
        let old = if index < known {
            chunk_len(conn, id)?
        } else {
            None
        };
        match old {
            None if from == 0 => {
                put(conn, id, part)?;
                inode.alloc += to as u64;
            }
            None => {
                let mut whole = vec![0; to];
                whole[from..].copy_from_slice(part);
                put(conn, id, &whole)?;
                inode.alloc += to as u64;
            }
            Some(len) if from == 0 && to >= len => {
                put(conn, id, part)?;
                inode.alloc += (to - len) as u64;
            }
            Some(len) if to <= len => {
                open_blob(conn, id, false)?.write_all_at(part, from)?;
            }
            Some(len) => {
                // The chunk grows, and most likely not for the last time: take
                // some advance, so that a file made of many small appends is not
                // rewritten each time.
                let grown = to.next_power_of_two().clamp(4096, CHUNK);
                let mut whole = vec![0; grown];
                open_blob(conn, id, true)?.read_at_exact(&mut whole[..len], 0)?;
                whole[from..to].copy_from_slice(part);
                put(conn, id, &whole)?;
                inode.alloc += (grown - len) as u64;
            }
        }
        at += part.len() as u64;
        data = rest;
    }
    inode.size = inode.size.max(end);
    Ok(())
}

/// Removes the chunks from `first` to `last`, included.
fn remove(conn: &Connection, inode: &mut Inode, first: u64, last: u64) -> Result<()> {
    let range = [id(inode.ino, first), id(inode.ino, last)];
    let sum: i64 = conn
        .prepare_cached("select ifnull(sum(length(data)), 0) from chunk where id between ? and ?")?
        .query_row(range, |r| r.get(0))?;
    if sum > 0 {
        conn.prepare_cached("delete from chunk where id between ? and ?")?
            .execute(range)?;
        inode.alloc -= sum as u64;
    }
    Ok(())
}

/// Zeroes bytes `from..to` of one chunk, and gives back what space it can.
fn clear(conn: &Connection, inode: &mut Inode, index: u64, from: usize, to: usize) -> Result<()> {
    let id = id(inode.ino, index);
    let Some(len) = chunk_len(conn, id)? else {
        return Ok(());
    };
    if from >= len {
        return Ok(());
    }
    if to < len {
        open_blob(conn, id, false)?.write_all_at(&vec![0; to - from], from)?;
    } else if from == 0 {
        remove(conn, inode, index, index)?;
    } else {
        conn.prepare_cached("update chunk set data = substr(data, 1, ?) where id = ?")?
            .execute(params![from as i64, id])?;
        inode.alloc -= (len - from) as u64;
    }
    Ok(())
}

/// Makes a hole.
fn punch(conn: &Connection, inode: &mut Inode, from: u64, to: u64) -> Result<()> {
    // Nothing exists past the end, not even the rest of the last chunk.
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

/// The whole content of a small file, such as the target of a symlink.
pub fn read_all(conn: &Connection, inode: &Inode) -> Result<Vec<u8>> {
    let mut buf = vec![0; inode.size as usize];
    read(conn, inode.ino, 0, &mut buf)?;
    Ok(buf)
}

/// Loads an inode that must be a regular file.
fn load_file(conn: &Connection, ino: Ino) -> Result<Inode> {
    let inode = Inode::load(conn, ino)?;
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
            // Space is not set aside: rewriting a chunk needs new space in the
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
            let mut query =
                conn.prepare_cached("select id from chunk where id between ? and ? order by id")?;
            let mut rows = query.query([id(ino, index), last_id(ino)])?;
            if what == Seek::Data {
                return match rows.next()? {
                    Some(row) => {
                        let found = row.get::<_, i64>(0)? as u64 & ((1 << CHUNK_BITS) - 1);
                        Ok(offset.max(found * CHUNK64))
                    }
                    None => refuse(libc::ENXIO),
                };
            }
            let mut end = index;
            while let Some(row) = rows.next()? {
                if row.get::<_, i64>(0)? != id(ino, end) {
                    break;
                }
                end += 1;
            }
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
