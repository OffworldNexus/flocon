//! The blocks of a file, planned before any row changes.
//!
//! A write is planned as virtual blocks: the blocks the file has after it, each with
//! the bytes it holds and the row that stores them. Planning reads nothing from the
//! image, except what the caller fetches, and the data of a `SqliteDataSource` when
//! it is read. The store then makes its rows match the plan.
//!
//! The engine before the rewrite had this module (`src/filesystem/blocks.rs` at
//! 9bad63d~1), with its names and shape. What changed, and why:
//! - a source borrows the bytes it holds: the data of a write is not copied into its plan;
//! - a block cut by a write keeps its row, so the store trims that row instead of
//!   inserting the pieces again and deleting it. The old way made small random writes
//!   a third as fast (#141);
//! - `plan_write` can say that a write overwrites stored bytes where they lie: then no
//!   block is added, cut or removed;
//! - a write past the end calls no `fetch`: it searches nothing;
//! - a source says what it is (`Kind`): the store binds new bytes, keeps null as null, and
//!   overwrites in place only the stored bytes that the row holds in full;
//! - errors are returned, not unwrapped or asserted, and sizes are checked, not cast.
//!
//! Until the write path uses this module (#141, S2), it is compiled for tests only.

use std::io::{self, Read, Seek, SeekFrom, Write};

use rusqlite::{Connection, MAIN_DB};

use super::{BLOCK_SIZE, Error, MAX_SIZE, Result, refuse};

/// Zeros are written this many at a time, so a run of them is never held whole.
const ZEROS: [u8; 4096] = [0; 4096];

/// Where the bytes of a range come from.
pub trait DataSource<'a> {
    /// Writes the bytes to `w`, and returns how many there are.
    fn read_to(&self, conn: &Connection, w: &mut dyn Write) -> Result<u64>;

    /// A view of `size` bytes from `offset` within this source.
    fn slice(&self, offset: u64, size: u64) -> Result<Box<dyn DataSource<'a> + 'a>>;

    /// How many bytes the source holds.
    fn size(&self) -> u64;

    /// What the source is, for the store: new bytes, zeros, or bytes of a row.
    fn kind(&self) -> Kind<'a>;

    /// A view of the same bytes. The bytes themselves are not copied.
    fn clone(&self) -> Box<dyn DataSource<'a> + 'a>;
}

/// What a source is. The store acts on it: new bytes are bound to a row, zeros are kept
/// as null where the row was null, and stored bytes are the ones a write may overwrite.
pub enum Kind<'a> {
    /// New bytes, borrowed from the write.
    Bytes(&'a [u8]),
    /// Zeros: a hole, or the data of a row that is null.
    Zeros,
    /// Bytes of row `row`, from `offset` in its data. The row holds `held` bytes from there,
    /// and the rest of the range reads as zeros: a row shorter than its range is damage,
    /// but its bytes are still read, and cut like any other.
    Stored { row: i64, offset: u64, held: u64 },
}

/// Bytes borrowed from the caller: the data of a write.
pub struct MemoryDataSource<'a> {
    data: &'a [u8],
}

impl<'a> MemoryDataSource<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }
}

impl<'a> DataSource<'a> for MemoryDataSource<'a> {
    fn read_to(&self, _conn: &Connection, w: &mut dyn Write) -> Result<u64> {
        w.write_all(self.data)?;
        Ok(self.data.len() as u64)
    }

    fn slice(&self, offset: u64, size: u64) -> Result<Box<dyn DataSource<'a> + 'a>> {
        let end = within(offset, size, self.size())?;
        let data: &'a [u8] = self.data;
        Ok(Box::new(MemoryDataSource {
            data: &data[index(offset)?..index(end)?],
        }))
    }

    fn size(&self) -> u64 {
        self.data.len() as u64
    }

    fn kind(&self) -> Kind<'a> {
        Kind::Bytes(self.data)
    }

    fn clone(&self) -> Box<dyn DataSource<'a> + 'a> {
        Box::new(MemoryDataSource { data: self.data })
    }
}

/// Zeros: what a hole reads as, and what a row with null data holds.
pub struct ZeroDataSource {
    size: u64,
}

impl ZeroDataSource {
    pub fn new(size: u64) -> Self {
        Self { size }
    }
}

impl<'a> DataSource<'a> for ZeroDataSource {
    fn read_to(&self, _conn: &Connection, w: &mut dyn Write) -> Result<u64> {
        write_zeros(w, self.size)
    }

    fn slice(&self, offset: u64, size: u64) -> Result<Box<dyn DataSource<'a> + 'a>> {
        within(offset, size, self.size)?;
        Ok(Box::new(ZeroDataSource::new(size)))
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn kind(&self) -> Kind<'a> {
        Kind::Zeros
    }

    fn clone(&self) -> Box<dyn DataSource<'a> + 'a> {
        Box::new(ZeroDataSource::new(self.size))
    }
}

/// Bytes of a row of `block`: `size` bytes from `offset` in its data. The row holds `held`
/// bytes from `offset`; the rest of the `size` reads as zeros.
pub struct SqliteDataSource {
    row: i64,
    offset: u64,
    held: u64,
    size: u64,
}

impl SqliteDataSource {
    pub fn new(row: i64, offset: u64, held: u64, size: u64) -> Self {
        Self {
            row,
            offset,
            held,
            size,
        }
    }
}

impl<'a> DataSource<'a> for SqliteDataSource {
    fn read_to(&self, conn: &Connection, w: &mut dyn Write) -> Result<u64> {
        let copy = self.held.min(self.size);
        if copy > 0 {
            let mut blob = conn.blob_open(MAIN_DB, "block", "data", self.row, true)?;
            blob.seek(SeekFrom::Start(self.offset))?;
            let copied = io::copy(&mut blob.take(copy), w)?;
            if copied != copy {
                return damaged(format!(
                    "block {} holds fewer bytes than its row says",
                    self.row
                ));
            }
        }
        write_zeros(w, self.size - copy)?;
        Ok(self.size)
    }

    fn slice(&self, offset: u64, size: u64) -> Result<Box<dyn DataSource<'a> + 'a>> {
        within(offset, size, self.size)?;
        Ok(Box::new(SqliteDataSource {
            row: self.row,
            offset: add(self.offset, offset)?,
            held: self.held.saturating_sub(offset),
            size,
        }))
    }

    fn size(&self) -> u64 {
        self.size
    }

    fn kind(&self) -> Kind<'a> {
        Kind::Stored {
            row: self.row,
            offset: self.offset,
            held: self.held,
        }
    }

    fn clone(&self) -> Box<dyn DataSource<'a> + 'a> {
        Box::new(SqliteDataSource {
            row: self.row,
            offset: self.offset,
            held: self.held,
            size: self.size,
        })
    }
}

/// A range of a file, `first_byte..=last_byte`, and the bytes it holds. `id` is the row
/// that stores the range, if one does. A block with an id keeps its row: the store
/// changes the row to this range, so a cut costs an update, not an insert and a delete.
pub struct WorkingBlock<'a> {
    pub id: Option<i64>,
    pub first_byte: u64,
    pub last_byte: u64,
    pub source: Box<dyn DataSource<'a> + 'a>,
}

impl<'a> WorkingBlock<'a> {
    /// A block of `first_byte..=last_byte` holding `source`, which must hold exactly
    /// that range. A mismatch is a damaged image, or a bug in the planning.
    pub fn new(
        id: Option<i64>,
        first_byte: u64,
        last_byte: u64,
        source: Box<dyn DataSource<'a> + 'a>,
    ) -> Result<Self> {
        let size = range_len(first_byte, last_byte)?;
        if source.size() != size {
            return damaged(format!(
                "block {first_byte}..={last_byte} holds {} bytes",
                source.size()
            ));
        }
        Ok(Self {
            id,
            first_byte,
            last_byte,
            source,
        })
    }

    /// A block of a file as the store holds it, in row `id`. `held` is the number of bytes
    /// the row's data has, or None when the data is null, which is zeros and stays null.
    /// A row shorter than its range is kept as it is: its bytes past the data read as zeros,
    /// as they always did, and a write does not overwrite them in place.
    pub fn stored(id: i64, first_byte: u64, last_byte: u64, held: Option<u64>) -> Result<Self> {
        let size = range_len(first_byte, last_byte)?;
        let source: Box<dyn DataSource<'a> + 'a> = match held {
            Some(held) => Box::new(SqliteDataSource::new(id, 0, held, size)),
            None => Box::new(ZeroDataSource::new(size)),
        };
        Self::new(Some(id), first_byte, last_byte, source)
    }

    /// Writes the bytes of the block to `w`. The data is not held in memory.
    pub fn concrete_data_to_writer(&self, conn: &Connection, w: &mut dyn Write) -> Result<u64> {
        self.source.read_to(conn, w)
    }

    /// The bytes of the block, as a vector.
    pub fn concrete_data(&self, conn: &Connection) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        self.concrete_data_to_writer(conn, &mut v)?;
        Ok(v)
    }

    /// The part of the block within `first_byte..=last_byte`, or None when the two do
    /// not meet. The part is a view of this block, so it keeps the row.
    pub fn clip(&self, first_byte: u64, last_byte: u64) -> Result<Option<WorkingBlock<'a>>> {
        query(first_byte, last_byte)?;
        let clipped_first = self.first_byte.max(first_byte);
        let clipped_last = self.last_byte.min(last_byte);
        if clipped_first > clipped_last {
            return Ok(None);
        }
        let source = self.source.slice(
            clipped_first - self.first_byte,
            clipped_last - clipped_first + 1,
        )?;
        Ok(Some(WorkingBlock {
            id: self.id,
            first_byte: clipped_first,
            last_byte: clipped_last,
            source,
        }))
    }

    /// The parts of the block outside `first_byte..=last_byte`: none when the range
    /// covers it, one when it cuts one end off, and two when it lies inside. The first
    /// part keeps the row. A part after it is a block of its own, with no row.
    pub fn remove(&self, first_byte: u64, last_byte: u64) -> Result<Vec<WorkingBlock<'a>>> {
        query(first_byte, last_byte)?;
        if last_byte < self.first_byte || first_byte > self.last_byte {
            return Ok(vec![WorkingBlock {
                id: self.id,
                first_byte: self.first_byte,
                last_byte: self.last_byte,
                source: self.source.clone(),
            }]);
        }
        if first_byte <= self.first_byte && last_byte >= self.last_byte {
            return Ok(Vec::new());
        }

        let mut result = Vec::new();
        if first_byte > self.first_byte {
            let left_last = first_byte - 1;
            let source = self.source.slice(0, left_last - self.first_byte + 1)?;
            result.push(WorkingBlock {
                id: self.id,
                first_byte: self.first_byte,
                last_byte: left_last,
                source,
            });
        }
        if last_byte < self.last_byte {
            let right_first = last_byte + 1;
            let source = self.source.slice(
                right_first - self.first_byte,
                self.last_byte - right_first + 1,
            )?;
            result.push(WorkingBlock {
                id: if result.is_empty() { self.id } else { None },
                first_byte: right_first,
                last_byte: self.last_byte,
                source,
            });
        }
        Ok(result)
    }
}

/// The blocks of a file in order. They never overlap.
pub struct Sequence<'a> {
    pub blocks: Vec<WorkingBlock<'a>>,
}

impl<'a> Sequence<'a> {
    /// The blocks, which must be in order and not overlap. A damaged image may not.
    pub fn new(blocks: Vec<WorkingBlock<'a>>) -> Result<Self> {
        for pair in blocks.windows(2) {
            // A block out of order starts before the one it follows ends, so this
            // catches both.
            if pair[1].first_byte <= pair[0].last_byte {
                return damaged(format!(
                    "blocks {}..={} and {}..={} overlap or are out of order",
                    pair[0].first_byte, pair[0].last_byte, pair[1].first_byte, pair[1].last_byte
                ));
            }
        }
        Ok(Self { blocks })
    }

    /// Writes the bytes of the whole sequence to `w`, with zeros in the gaps between its
    /// blocks. It starts at the first block: a reader that wants a hole before it writes
    /// the zeros itself.
    pub fn concrete_data_to_writer(&self, conn: &Connection, w: &mut dyn Write) -> Result<u64> {
        let Some(first) = self.blocks.first() else {
            return Ok(0);
        };
        let mut total = 0;
        let mut next = first.first_byte;
        for block in &self.blocks {
            let Some(gap) = block.first_byte.checked_sub(next) else {
                return damaged(format!(
                    "block {} starts inside the one before it",
                    block.first_byte
                ));
            };
            total += write_zeros(w, gap)?;
            total += block.concrete_data_to_writer(conn, w)?;
            next = block.last_byte + 1;
        }
        Ok(total)
    }

    /// The bytes of the whole sequence, with zeros in the gaps.
    pub fn concrete_data(&self, conn: &Connection) -> Result<Vec<u8>> {
        let mut v = Vec::new();
        self.concrete_data_to_writer(conn, &mut v)?;
        Ok(v)
    }

    /// The sequence clipped to `first_byte..=last_byte`.
    pub fn clip(&self, first_byte: u64, last_byte: u64) -> Result<Sequence<'a>> {
        let mut clipped = Vec::new();
        for block in &self.blocks {
            if let Some(part) = block.clip(first_byte, last_byte)? {
                clipped.push(part);
            }
        }
        Sequence::new(clipped)
    }

    /// The sequence with `block` in it. The blocks it overlaps give up the part it
    /// covers, and the block takes its place.
    pub fn replace(&self, block: WorkingBlock<'a>) -> Result<Sequence<'a>> {
        let (first, last) = (block.first_byte, block.last_byte);
        let mut blocks = vec![block];
        for existing in &self.blocks {
            blocks.extend(existing.remove(first, last)?);
        }
        blocks.sort_by_key(|b| b.first_byte);
        Sequence::new(blocks)
    }
}

/// What a write does to the blocks of a file.
pub enum WritePlan<'a> {
    /// The write overwrites stored bytes where they lie. Each part goes into its row,
    /// and no block is added, cut or removed.
    InPlace(Vec<InPlace<'a>>),
    /// The blocks the file has after the write. The store makes its rows match them: a
    /// block with no row is inserted, a row that no block keeps is deleted, and a row
    /// whose range changed is trimmed.
    Blocks(Sequence<'a>),
}

/// Bytes of a write that go into a stored row, `offset` bytes from the start of its data.
pub struct InPlace<'a> {
    pub row: i64,
    pub offset: u64,
    pub data: &'a [u8],
}

/// Plans a write of `data` at `offset` in a file of `size` bytes. `fetch(from, to)` gives
/// the blocks that overlap `from..to`, in order. It is called only when the write starts
/// inside the file: a sound image holds no block past its end, so a write past the end
/// searches nothing.
pub fn plan_write<'a>(
    size: u64,
    offset: u64,
    data: &'a [u8],
    fetch: impl FnOnce(u64, u64) -> Result<Sequence<'a>>,
) -> Result<WritePlan<'a>> {
    if data.is_empty() {
        return Ok(WritePlan::InPlace(Vec::new()));
    }
    let end = match offset.checked_add(data.len() as u64) {
        Some(end) if end <= MAX_SIZE => end,
        _ => return refuse(libc::EFBIG),
    };
    let existing = if offset < size {
        fetch(offset, end)?
    } else {
        Sequence::new(Vec::new())?
    };
    if offset < size
        && let Some(parts) = in_place(&existing, offset, end, data)?
    {
        return Ok(WritePlan::InPlace(parts));
    }

    let mut blocks = existing;
    let mut at = offset;
    for part in data.chunks(BLOCK_SIZE) {
        let part_end = at + part.len() as u64;
        let block = WorkingBlock::new(
            None,
            at,
            part_end - 1,
            Box::new(MemoryDataSource::new(part)),
        )?;
        blocks = blocks.replace(block)?;
        at = part_end;
    }
    Ok(WritePlan::Blocks(blocks))
}

/// The parts of `data`, which is written at `from`, that lie over stored bytes. Only when
/// rows that hold their whole range cover all of `from..to`, end to end. Nothing else
/// qualifies, and the write is cut as any change: a byte with no block, a block of zeros,
/// and a row that holds less than its range (its bytes past the data are zeros, and must
/// not be written past the end of the data). Overlapping blocks never get here: `Sequence::new`
/// refuses them as damage.
fn in_place<'a>(
    blocks: &Sequence<'a>,
    from: u64,
    to: u64,
    data: &'a [u8],
) -> Result<Option<Vec<InPlace<'a>>>> {
    let mut parts = Vec::new();
    let mut next = from;
    for block in &blocks.blocks {
        if next >= to {
            break;
        }
        // Sorted and not overlapping, so a block that covers `next` starts at or before it.
        if block.first_byte > next || block.last_byte < next {
            return Ok(None);
        }
        let Kind::Stored { row, offset, held } = block.source.kind() else {
            return Ok(None);
        };
        if held != block.last_byte - block.first_byte + 1 {
            return Ok(None);
        }
        let part_to = (block.last_byte + 1).min(to);
        parts.push(InPlace {
            row,
            offset: add(offset, next - block.first_byte)?,
            data: &data[index(next - from)?..index(part_to - from)?],
        });
        next = part_to;
    }
    if next < to {
        return Ok(None);
    }
    Ok(Some(parts))
}

/// Zeros, `count` of them.
fn write_zeros(w: &mut dyn Write, count: u64) -> Result<u64> {
    let mut left = count;
    while left > 0 {
        let n = left.min(ZEROS.len() as u64) as usize;
        w.write_all(&ZEROS[..n])?;
        left -= n as u64;
    }
    Ok(count)
}

/// The number of bytes in `first..=last`, which must be a range of the file.
fn range_len(first: u64, last: u64) -> Result<u64> {
    if first > last || last >= MAX_SIZE {
        return damaged(format!("block {first}..={last} is not a range of the file"));
    }
    Ok(last - first + 1)
}

/// A range asked for, which must be a range of the file.
fn query(first: u64, last: u64) -> Result<()> {
    if first > last || last >= MAX_SIZE {
        return refuse(libc::EINVAL);
    }
    Ok(())
}

/// The end of `offset..offset + size` within a source of `total` bytes. An error when
/// the range does not fit in it.
fn within(offset: u64, size: u64, total: u64) -> Result<u64> {
    match offset.checked_add(size) {
        Some(end) if end <= total => Ok(end),
        _ => refuse(libc::EINVAL),
    }
}

fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).map_or_else(|| refuse(libc::EINVAL), Ok)
}

/// A position in a slice or a vector. A value beyond what this platform indexes is refused.
fn index(n: u64) -> Result<usize> {
    usize::try_from(n).map_or_else(|_| refuse(libc::EFBIG), Ok)
}

fn damaged<T>(why: String) -> Result<T> {
    Err(Error::Image(format!("{why}: the image is damaged")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;
    use std::cell::Cell;

    // The planning tests use no connection at all. The tests that read bytes use an in-memory
    // database with the one table that stored sources read: no image is made.

    fn database(rows: &[(i64, &[u8])]) -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("create table block (id integer primary key, data blob)", [])
            .unwrap();
        for (id, data) in rows {
            conn.execute(
                "insert into block (id, data) values (?1, ?2)",
                params![id, data],
            )
            .unwrap();
        }
        conn
    }

    /// A block of row `id` holding `first..=last`, with its data (or zeros when `held` is None).
    fn stored<'a>(id: i64, first: u64, last: u64, held: Option<u64>) -> WorkingBlock<'a> {
        WorkingBlock::stored(id, first, last, held).unwrap()
    }

    /// The blocks as (row, first, last), in order.
    fn shape(seq: &Sequence) -> Vec<(Option<i64>, u64, u64)> {
        seq.blocks
            .iter()
            .map(|b| (b.id, b.first_byte, b.last_byte))
            .collect()
    }

    fn blocks_of<'a>(plan: WritePlan<'a>) -> Sequence<'a> {
        match plan {
            WritePlan::Blocks(seq) => seq,
            WritePlan::InPlace(_) => panic!("the write was planned in place"),
        }
    }

    #[test]
    fn memory_source_reads_and_slices_the_bytes_it_borrows() {
        let conn = database(&[]);
        let data = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        let source = MemoryDataSource::new(&data);
        assert_eq!(source.size(), 10);

        let mut out = Vec::new();
        assert_eq!(source.read_to(&conn, &mut out).unwrap(), 10);
        assert_eq!(out, data);

        let sliced = source.slice(2, 5).unwrap();
        let mut out = Vec::new();
        sliced.read_to(&conn, &mut out).unwrap();
        assert_eq!(out, [2, 3, 4, 5, 6]);
        assert!(source.slice(6, 5).is_err());
    }

    #[test]
    fn zero_source_writes_zeros_past_one_chunk() {
        let conn = database(&[]);
        let source = ZeroDataSource::new(10_000);
        let mut out = Vec::new();
        assert_eq!(source.read_to(&conn, &mut out).unwrap(), 10_000);
        assert_eq!(out, vec![0; 10_000]);

        let sliced = source.slice(5, 10).unwrap();
        assert_eq!(sliced.size(), 10);
        assert!(source.slice(9_995, 10).is_err());
    }

    #[test]
    fn sqlite_source_reads_its_window_and_the_held_bytes_then_zeros() {
        let conn = database(&[(1, b"0123456789")]);
        let source = SqliteDataSource::new(1, 3, 7, 4);
        let mut out = Vec::new();
        assert_eq!(source.read_to(&conn, &mut out).unwrap(), 4);
        assert_eq!(out, b"3456");

        let sliced = SqliteDataSource::new(1, 0, 10, 10).slice(3, 4).unwrap();
        let mut out = Vec::new();
        sliced.read_to(&conn, &mut out).unwrap();
        assert_eq!(out, b"3456");
        assert!(matches!(
            sliced.kind(),
            Kind::Stored {
                row: 1,
                offset: 3,
                held: 7
            }
        ));

        // A row that holds two bytes from offset 8: the rest of the range is zeros.
        let short = SqliteDataSource::new(1, 8, 2, 5);
        let mut out = Vec::new();
        short.read_to(&conn, &mut out).unwrap();
        assert_eq!(out, b"89\0\0\0");

        // A row that says it holds more than it does is damage.
        let lying = SqliteDataSource::new(1, 8, 5, 5);
        let mut out = Vec::new();
        assert!(lying.read_to(&conn, &mut out).is_err());
    }

    #[test]
    fn a_block_refuses_a_source_of_another_size_but_carries_a_short_row() {
        let data = [1u8; 4];
        assert!(WorkingBlock::new(None, 0, 4, Box::new(MemoryDataSource::new(&data))).is_err());
        assert!(WorkingBlock::new(None, 5, 4, Box::new(MemoryDataSource::new(&data))).is_err());
        // A row shorter than its range is kept: it is a block like any other, and its
        // bytes past the data are zeros.
        let short = WorkingBlock::stored(1, 0, 9, Some(4)).unwrap();
        assert_eq!(short.source.size(), 10);
        assert!(matches!(
            short.source.kind(),
            Kind::Stored {
                row: 1,
                offset: 0,
                held: 4
            }
        ));
        // Null data is zeros over the range, and the row is kept as null.
        let zeros = WorkingBlock::stored(2, 0, 9, None).unwrap();
        assert_eq!(zeros.source.size(), 10);
        assert!(matches!(zeros.source.kind(), Kind::Zeros));
    }

    /// A short row reads its data and zeros: cut, it gives up its data and keeps its row for
    /// the part before the write, and the part after it reads zeros.
    #[test]
    fn a_short_block_is_cut_and_reads_zeros_past_its_data() {
        let conn = database(&[(1, b"0123")]);
        let block = WorkingBlock::stored(1, 0, 9, Some(4)).unwrap();
        assert_eq!(block.concrete_data(&conn).unwrap(), b"0123\0\0\0\0\0\0");

        let kept = block.remove(2, 3).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!((kept[0].id, kept[0].last_byte), (Some(1), 1));
        assert_eq!(kept[0].concrete_data(&conn).unwrap(), b"01");
        assert_eq!(
            (kept[1].id, kept[1].first_byte, kept[1].last_byte),
            (None, 4, 9)
        );
        assert_eq!(kept[1].concrete_data(&conn).unwrap(), vec![0; 6]);
    }

    #[test]
    fn clip_keeps_the_row_of_the_part_it_keeps() {
        let conn = database(&[(1, b"0123456789")]);
        let block = stored(1, 5, 14, Some(10));

        assert!(block.clip(20, 30).unwrap().is_none());

        let part = block.clip(10, 20).unwrap().unwrap();
        assert_eq!(
            (part.id, part.first_byte, part.last_byte),
            (Some(1), 10, 14)
        );
        assert_eq!(part.concrete_data(&conn).unwrap(), b"56789");

        let part = block.clip(12, 26).unwrap().unwrap();
        assert_eq!(
            (part.id, part.first_byte, part.last_byte),
            (Some(1), 12, 14)
        );
        assert_eq!(part.concrete_data(&conn).unwrap(), b"789");
    }

    #[test]
    fn remove_gives_up_the_row_to_one_part_only() {
        let conn = database(&[(1, b"0123456789")]);
        let block = stored(1, 5, 14, Some(10));

        // Outside the block: the block itself.
        let kept = block.remove(0, 4).unwrap();
        assert_eq!(shape(&Sequence::new(kept).unwrap()), vec![(Some(1), 5, 14)]);

        // Covering the block: nothing is left.
        assert!(block.remove(5, 14).unwrap().is_empty());

        // Cut at the left: the right part is the only part, so it keeps the row.
        let kept = block.remove(3, 7).unwrap();
        assert_eq!(shape(&Sequence::new(kept).unwrap()), vec![(Some(1), 8, 14)]);

        // Cut at the right: the left part keeps the row.
        let kept = block.remove(12, 14).unwrap();
        let left = &kept[0];
        assert_eq!((left.id, left.first_byte, left.last_byte), (Some(1), 5, 11));
        assert_eq!(left.concrete_data(&conn).unwrap(), b"0123456");

        // A hole inside: the left part keeps the row, the right part is new.
        let kept = block.remove(7, 10).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(
            (kept[0].id, kept[0].first_byte, kept[0].last_byte),
            (Some(1), 5, 6)
        );
        assert_eq!(kept[0].concrete_data(&conn).unwrap(), b"01");
        assert_eq!(
            (kept[1].id, kept[1].first_byte, kept[1].last_byte),
            (None, 11, 14)
        );
        assert_eq!(kept[1].concrete_data(&conn).unwrap(), b"6789");
    }

    #[test]
    fn a_sequence_refuses_blocks_that_overlap_or_are_out_of_order() {
        let a = stored(1, 0, 9, Some(10));
        let b = stored(2, 9, 12, Some(4));
        assert!(Sequence::new(vec![a, b]).is_err());
        let a = stored(1, 10, 19, Some(10));
        let b = stored(2, 0, 9, Some(10));
        assert!(Sequence::new(vec![a, b]).is_err());
    }

    #[test]
    fn a_sequence_writes_zeros_in_its_gaps() {
        let conn = database(&[]);
        let a = WorkingBlock::new(None, 0, 2, Box::new(MemoryDataSource::new(b"abc"))).unwrap();
        let b = WorkingBlock::new(None, 5, 7, Box::new(MemoryDataSource::new(b"def"))).unwrap();
        let seq = Sequence::new(vec![a, b]).unwrap();
        assert_eq!(seq.concrete_data(&conn).unwrap(), b"abc\0\0def");
    }

    #[test]
    fn sequence_clip_keeps_the_blocks_within_the_range() {
        let conn = database(&[(1, b"abcdefghijk"), (2, b"lmnopq"), (3, b"rstuvwxyz")]);
        let seq = Sequence::new(vec![
            stored(1, 0, 10, Some(11)),
            stored(2, 11, 16, Some(6)),
            stored(3, 17, 25, Some(9)),
        ])
        .unwrap();

        let clipped = seq.clip(10, 20).unwrap();
        assert_eq!(
            shape(&clipped),
            vec![(Some(1), 10, 10), (Some(2), 11, 16), (Some(3), 17, 20)]
        );
        assert_eq!(clipped.blocks[0].concrete_data(&conn).unwrap(), b"k");
        assert_eq!(clipped.blocks[2].concrete_data(&conn).unwrap(), b"rstu");
    }

    #[test]
    fn replace_cuts_the_blocks_it_overlaps() {
        let conn = database(&[(1, b"abcdefghijk"), (2, b"lmnopq")]);
        let seq =
            Sequence::new(vec![stored(1, 0, 10, Some(11)), stored(2, 11, 16, Some(6))]).unwrap();
        let new = WorkingBlock::new(None, 8, 10, Box::new(MemoryDataSource::new(b"XXX"))).unwrap();

        let replaced = seq.replace(new).unwrap();
        assert_eq!(
            shape(&replaced),
            vec![(Some(1), 0, 7), (None, 8, 10), (Some(2), 11, 16)]
        );
        assert_eq!(replaced.concrete_data(&conn).unwrap(), b"abcdefghXXXlmnopq");
    }

    /// A write that starts at the end of the file searches nothing and plans one new block.
    #[test]
    fn a_write_past_the_end_searches_nothing() {
        let searches = Cell::new(0);
        let data = [7u8; 4096];
        let plan = plan_write(8192, 8192, &data, |_, _| {
            searches.set(searches.get() + 1);
            Sequence::new(Vec::new())
        })
        .unwrap();
        assert_eq!(searches.get(), 0);
        let seq = blocks_of(plan);
        assert_eq!(shape(&seq), vec![(None, 8192, 8192 + 4095)]);
    }

    #[test]
    fn an_empty_write_plans_nothing_and_searches_nothing() {
        let searches = Cell::new(0);
        let plan = plan_write(10, 3, &[], |_, _| {
            searches.set(searches.get() + 1);
            Sequence::new(Vec::new())
        })
        .unwrap();
        assert_eq!(searches.get(), 0);
        assert!(matches!(plan, WritePlan::InPlace(parts) if parts.is_empty()));
    }

    #[test]
    fn a_write_past_the_largest_file_is_refused() {
        let data = [0u8; 2];
        let plan = plan_write(0, MAX_SIZE - 1, &data, |_, _| Sequence::new(Vec::new()));
        assert!(plan.is_err());
    }

    /// Stored bytes that cover the whole write are overwritten where they lie, row by row,
    /// with the part of the write that falls in each.
    #[test]
    fn a_write_over_stored_bytes_is_planned_in_place() {
        let data: Vec<u8> = (100..110).collect();
        let fetched = Cell::new(0);
        let plan = plan_write(30, 5, &data, |from, to| {
            fetched.set(fetched.get() + 1);
            assert_eq!((from, to), (5, 15));
            Sequence::new(vec![stored(1, 0, 9, Some(10)), stored(2, 10, 19, Some(10))])
        })
        .unwrap();
        assert_eq!(fetched.get(), 1);
        let WritePlan::InPlace(parts) = plan else {
            panic!("planned as blocks, not in place");
        };
        assert_eq!(parts.len(), 2);
        assert_eq!(
            (parts[0].row, parts[0].offset, parts[0].data),
            (1, 5, &data[..5])
        );
        assert_eq!(
            (parts[1].row, parts[1].offset, parts[1].data),
            (2, 0, &data[5..])
        );
    }

    /// The offset in a row counts from its data, not from its range, and a stored
    /// block that is a view of its row keeps that view.
    #[test]
    fn an_in_place_part_is_offset_in_the_row_it_is_stored_in() {
        let data = [9u8; 3];
        let window = WorkingBlock::new(
            Some(4),
            20,
            29,
            Box::new(SqliteDataSource::new(4, 6, 10, 10)),
        )
        .unwrap();
        let plan = plan_write(40, 22, &data, |_, _| Sequence::new(vec![window])).unwrap();
        let WritePlan::InPlace(parts) = plan else {
            panic!("planned as blocks, not in place");
        };
        assert_eq!((parts[0].row, parts[0].offset), (4, 6 + 2));
    }

    /// Zeros, a hole, and a write that runs past the end are not overwritten in place: they
    /// are cut as any change.
    #[test]
    fn a_write_that_is_not_over_stored_bytes_is_cut_not_overwritten() {
        let data = [1u8; 4];
        // Zeros.
        let plan = plan_write(10, 2, &data, |_, _| {
            Sequence::new(vec![stored(1, 0, 9, None)])
        })
        .unwrap();
        assert!(matches!(plan, WritePlan::Blocks(_)));
        // A hole after the first block.
        let plan = plan_write(30, 8, &data, |_, _| {
            Sequence::new(vec![stored(1, 0, 9, Some(10))])
        })
        .unwrap();
        assert!(matches!(plan, WritePlan::Blocks(_)));
        // Past the end of the file: the bytes beyond it have no block.
        let plan = plan_write(10, 8, &[2u8; 6], |_, _| {
            Sequence::new(vec![stored(1, 0, 9, Some(10))])
        })
        .unwrap();
        assert!(matches!(plan, WritePlan::Blocks(_)));
    }

    /// A write over a row that holds less than its range is cut: it is not an error, and the
    /// data past the row's end is not written in place.
    #[test]
    fn a_write_over_a_short_block_is_cut_not_refused() {
        let conn = database(&[(1, b"0123")]);
        let data = [1u8; 4];
        let plan = plan_write(10, 2, &data, |_, _| {
            Sequence::new(vec![stored(1, 0, 9, Some(4))])
        })
        .unwrap();
        let seq = blocks_of(plan);
        assert_eq!(
            shape(&seq),
            vec![(Some(1), 0, 1), (None, 2, 5), (None, 6, 9)]
        );
        assert_eq!(
            seq.concrete_data(&conn).unwrap(),
            [b'0', b'1', 1, 1, 1, 1, 0, 0, 0, 0]
        );
    }

    /// A write inside a null block: the row before keeps the null, the new bytes are bound
    /// as new, and the tail has no row and is zeros, which the store keeps as null.
    #[test]
    fn a_write_inside_a_null_block_leaves_a_tail_with_no_row_that_is_zeros() {
        let data = [1u8; 4];
        let plan = plan_write(10, 2, &data, |_, _| {
            Sequence::new(vec![stored(1, 0, 9, None)])
        })
        .unwrap();
        let seq = blocks_of(plan);
        assert_eq!(
            shape(&seq),
            vec![(Some(1), 0, 1), (None, 2, 5), (None, 6, 9)]
        );
        assert!(matches!(seq.blocks[0].source.kind(), Kind::Zeros));
        assert!(matches!(seq.blocks[1].source.kind(), Kind::Bytes(b) if b == data));
        let tail = &seq.blocks[2];
        assert!(matches!(tail.source.kind(), Kind::Zeros));
        assert_eq!(tail.id, None);
    }

    /// Blocks that overlap are damage, and a write over them is refused before any change.
    #[test]
    fn a_write_over_overlapping_blocks_is_refused_as_damage() {
        let data = [1u8; 4];
        let plan = plan_write(30, 5, &data, |_, _| {
            Sequence::new(vec![stored(1, 0, 9, Some(10)), stored(2, 8, 12, Some(5))])
        });
        assert!(plan.is_err());
    }

    /// A write inside a block cuts it: the part before keeps the row, the new bytes are a
    /// block with no row, and the part after is a block of its own.
    #[test]
    fn a_write_inside_a_block_splits_it_into_blocks_that_hold_the_bytes_in_order() {
        let conn = database(&[(1, b"0123456789"), (3, b"abcdefghij")]);
        let data = [b'X'; 12];
        let fetched = Sequence::new(vec![
            stored(1, 0, 9, Some(10)),
            stored(2, 10, 19, None),
            stored(3, 20, 29, Some(10)),
        ])
        .unwrap();
        let plan = plan_write(30, 4, &data, |_, _| Ok(fetched)).unwrap();
        let seq = blocks_of(plan);
        assert_eq!(
            shape(&seq),
            vec![
                (Some(1), 0, 3),
                (None, 4, 15),
                (Some(2), 16, 19),
                (Some(3), 20, 29),
            ]
        );
        assert_eq!(
            seq.concrete_data(&conn).unwrap(),
            b"0123XXXXXXXXXXXX\0\0\0\0abcdefghij"
        );
    }

    /// A block a write covers whole is removed from the plan; its row goes with it.
    #[test]
    fn a_write_that_covers_a_block_removes_it() {
        let data = [b'Z'; 20];
        let plan = plan_write(30, 2, &data, |_, _| {
            Sequence::new(vec![
                stored(1, 0, 9, Some(10)),
                stored(2, 10, 19, None),
                stored(3, 20, 29, Some(10)),
            ])
        })
        .unwrap();
        let seq = blocks_of(plan);
        assert_eq!(
            shape(&seq),
            vec![(Some(1), 0, 1), (None, 2, 21), (Some(3), 22, 29)]
        );
    }

    /// A write longer than a block is planned in blocks of the block size.
    #[test]
    fn a_long_write_is_planned_in_blocks_of_the_block_size() {
        let data = vec![1u8; BLOCK_SIZE + 1];
        let plan = plan_write(0, 0, &data, |_, _| Sequence::new(Vec::new())).unwrap();
        let seq = blocks_of(plan);
        assert_eq!(
            shape(&seq),
            vec![
                (None, 0, BLOCK_SIZE as u64 - 1),
                (None, BLOCK_SIZE as u64, BLOCK_SIZE as u64)
            ]
        );
        assert_eq!(
            seq.blocks[1].concrete_data(&database(&[])).unwrap(),
            vec![1]
        );
    }
}
