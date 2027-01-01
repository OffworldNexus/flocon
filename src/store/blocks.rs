//! The blocks of a file, planned before any row changes.
//!
//! A change of a file's content is planned here, under the writer's lock, from the blocks it
//! overlaps. Each of them is cut by the change: the first piece that is left keeps the row
//! (`Change::Trim`), the other pieces are new blocks (`Change::Insert`), and a row that nothing
//! of it is left in is removed (`Change::Delete`). A write over stored bytes that the rows hold
//! in full is planned in place instead: its parts go into the rows, and no row is added, cut or
//! removed (`Plan::InPlace`). A plan says what it costs: `reserve` is the room the store needs
//! before it starts. The store applies a plan in the order of `data::apply`: it reads what it
//! stores first, then deletes, trims and inserts.
//!
//! The engine before the rewrite had this module (`src/filesystem/blocks.rs` at 9bad63d~1), with
//! its names kept where the shape still fits: `WorkingBlock`, `Sequence`, `replace`, `clip`,
//! `remove`. Renamed: `DataSource::read_to` is `read_into`, and `Sequence::concrete_data_to_writer`
//! is `concrete_data_into`; both fill a slice, where the writer made a copy through a buffer of its
//! own. `WorkingBlock::concrete_data_to_writer` and `concrete_data` are gone: a write reads the
//! bytes it stores from the source. What changed, and why:
//! - a source borrows the bytes it holds: the data of a write is not copied into its plan, which
//!   is applied within the same call;
//! - a source says what it is (`Kind`): new bytes are bound, zeros stay null, and a row that holds
//!   less than its range reads as zeros past its data;
//! - the first piece of a block that a change cuts keeps the row, so the store trims that row
//!   instead of inserting the pieces and deleting it. The engine at 9dc10fe did the same (`carve`
//!   and `trim_end` in `src/store/data.rs`), and the old way made small random writes a third as
//!   fast (#141);
//! - the bytes of a read go into the output itself, one read per row, as the engine at 9dc10fe
//!   did: `read_into` fills a slice, and no copy goes through a buffer of its own;
//! - `Sequence::resolved` gives overlapping blocks of a damaged file the bytes of the block that
//!   starts latest, as a read always showed them. Sound blocks are not changed by it;
//! - `Sequence::clip` moves the blocks that lie in the range and clips only the two at its ends,
//!   so a block inside the range is boxed once;
//! - a write over stored bytes is planned in place only when the row holds its whole range, and
//!   blocks that overlap (damage) are never written in place;
//! - a write past the end calls no `fetch`: it searches nothing;
//! - a stored row may hold any range SQL holds, past `MAX_SIZE` too: the triggers accept it, and
//!   it reads as it was stored. `MAX_SIZE` limits what a write asks for, not the rows;
//! - errors are returned, not unwrapped or asserted, and sizes are checked, not cast.
//!
//! The data of rows is read through one `Reader`, whose blob moves from row to row.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::blob::Blob;
use rusqlite::{Connection, MAIN_DB};

use super::{BLOCK_SIZE, Error, MAX_SIZE, Result, refuse};

/// The largest position that SQL holds in a `block` row. A damaged image may have rows that reach
/// past `MAX_SIZE`, and those are read as they are stored: only what a write asks for is limited.
const MAX_ROW: u64 = i64::MAX as u64;

/// Where the bytes of a range come from.
pub trait DataSource<'a> {
    /// Fills `out`, which is exactly `size()` bytes long, with the bytes of the source.
    fn read_into(&self, reader: &mut Reader<'_>, out: &mut [u8]) -> Result<()>;

    /// A view of `size` bytes from `offset` within this source.
    fn slice(&self, offset: u64, size: u64) -> Result<Box<dyn DataSource<'a> + 'a>>;

    /// How many bytes the source holds.
    fn size(&self) -> u64;

    /// What the source is, for the store.
    fn kind(&self) -> Kind<'a>;

    /// A view of the same bytes. The bytes themselves are not copied.
    fn clone(&self) -> Box<dyn DataSource<'a> + 'a>;
}

/// What a source is. The store acts on it: new bytes are bound to a row, zeros are kept as null
/// where the row was null, and stored bytes are the ones a write may overwrite.
pub enum Kind<'a> {
    /// New bytes, borrowed from the write.
    Bytes(&'a [u8]),
    /// Zeros: a hole, or the data of a row that is null.
    Zeros,
    /// Bytes of row `row`, from `offset` in its data. The row holds `held` bytes from there, and
    /// the rest of the range reads as zeros. A row that holds more than its range is never
    /// overwritten in place: its extra bytes are not read, and go when the row is trimmed.
    Stored { row: i64, offset: u64, held: u64 },
}

/// Reads the data of rows. Its blob stays open and moves from row to row with `reopen`, so a read
/// over many blocks opens one blob.
pub struct Reader<'c> {
    conn: &'c Connection,
    blob: Option<Blob<'c>>,
}

impl<'c> Reader<'c> {
    pub fn new(conn: &'c Connection) -> Self {
        Self { conn, blob: None }
    }

    /// The data of `row`, open for reading. The row must hold data, not null.
    fn blob(&mut self, row: i64) -> Result<&mut Blob<'c>> {
        let conn = self.conn;
        let blob = match self.blob.take() {
            Some(mut blob) => {
                blob.reopen(row)?;
                blob
            }
            None => conn.blob_open(MAIN_DB, "block", "data", row, true)?,
        };
        Ok(self.blob.insert(blob))
    }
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
    fn read_into(&self, _reader: &mut Reader<'_>, out: &mut [u8]) -> Result<()> {
        sized(out, self.size())?;
        out.copy_from_slice(self.data);
        Ok(())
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
    fn read_into(&self, _reader: &mut Reader<'_>, out: &mut [u8]) -> Result<()> {
        sized(out, self.size)?;
        out.fill(0);
        Ok(())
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

/// Bytes of a row of `block`: `size` bytes from `offset` in its data. The row holds `held` bytes
/// from `offset`; the rest of the `size` reads as zeros.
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
    fn read_into(&self, reader: &mut Reader<'_>, out: &mut [u8]) -> Result<()> {
        sized(out, self.size)?;
        let copy = self.held.min(self.size);
        let n = index(copy)?;
        if copy > 0 {
            let blob = reader.blob(self.row)?;
            // One positional read into `out`: the blob is not read through a buffer of its own.
            if (blob.len() as u64) < add(self.offset, copy)? {
                return damaged(format!(
                    "block {} holds fewer bytes than its row says",
                    self.row
                ));
            }
            blob.read_at_exact(&mut out[..n], index(self.offset)?)?;
        }
        out[n..].fill(0);
        Ok(())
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

/// A range of a file, `first_byte..=last_byte`, and the bytes it holds. `id` is the row that
/// stores the range, if one does. A block with an id keeps its row: the store changes the row to
/// this range.
pub struct WorkingBlock<'a> {
    pub id: Option<i64>,
    pub first_byte: u64,
    pub last_byte: u64,
    pub source: Box<dyn DataSource<'a> + 'a>,
}

impl<'a> WorkingBlock<'a> {
    /// A block of `first_byte..=last_byte` holding `source`, which must hold exactly that range.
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

    /// A block of a file as the store holds it, in row `id`. `held` is the number of bytes the
    /// row's data has, or None when the data is null, which is zeros and stays null. A row shorter
    /// than its range is kept as it is: its bytes past the data read as zeros.
    pub fn stored(id: i64, first_byte: u64, last_byte: u64, held: Option<u64>) -> Result<Self> {
        let size = range_len(first_byte, last_byte)?;
        let source: Box<dyn DataSource<'a> + 'a> = match held {
            Some(held) => Box::new(SqliteDataSource::new(id, 0, held, size)),
            None => Box::new(ZeroDataSource::new(size)),
        };
        Self::new(Some(id), first_byte, last_byte, source)
    }

    /// The part of the block within `first_byte..=last_byte`, or None when the two do not meet.
    /// The part is a view of this block. It keeps the row only when it is the whole block: a part
    /// of a row is not a row of its own.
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
        let id = if clipped_first == self.first_byte && clipped_last == self.last_byte {
            self.id
        } else {
            None
        };
        Ok(Some(WorkingBlock {
            id,
            first_byte: clipped_first,
            last_byte: clipped_last,
            source,
        }))
    }

    /// The parts of the block outside `first_byte..=last_byte`: none when the range covers it,
    /// one when it cuts one end off, and two when it lies inside. The first part keeps the row. A
    /// part after it is a block of its own, with no row.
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

/// The blocks of a file, in order of their first byte. A sound file's blocks do not overlap. A
/// damaged one's may: `resolved` puts them in order before they are read, and the store's in-place
/// check refuses them, so a write never goes into one of them.
pub struct Sequence<'a> {
    pub blocks: Vec<WorkingBlock<'a>>,
}

impl<'a> Sequence<'a> {
    pub fn new(blocks: Vec<WorkingBlock<'a>>) -> Self {
        Self { blocks }
    }

    /// Fills `out` with the bytes of `first_byte..=last_byte`: a block's bytes where it lies, and
    /// zeros where no block does, at either end of the range too. `out` is exactly the range. Each
    /// block is read into its part of `out` by its source, and a block inside the range is not
    /// clipped. The blocks must not overlap: see `resolved`.
    pub fn concrete_data_into(
        &self,
        reader: &mut Reader<'_>,
        first_byte: u64,
        last_byte: u64,
        out: &mut [u8],
    ) -> Result<()> {
        query(first_byte, last_byte)?;
        if out.len() as u64 != last_byte - first_byte + 1 {
            return refuse(libc::EINVAL);
        }
        // The next byte to fill: everything before it is filled.
        let mut next = first_byte;
        for block in &self.blocks {
            if block.first_byte > last_byte || block.last_byte < next {
                continue;
            }
            if block.first_byte > next {
                let (from, to) = span(next, block.first_byte, first_byte)?;
                out[from..to].fill(0);
                next = block.first_byte;
            }
            if block.first_byte >= next && block.last_byte <= last_byte {
                let (from, to) = span(block.first_byte, block.last_byte + 1, first_byte)?;
                block.source.read_into(reader, &mut out[from..to])?;
                next = block.last_byte + 1;
            } else if let Some(part) = block.clip(next, last_byte)? {
                let (from, to) = span(part.first_byte, part.last_byte + 1, first_byte)?;
                part.source.read_into(reader, &mut out[from..to])?;
                next = part.last_byte + 1;
            }
        }
        if next <= last_byte {
            out[index(next - first_byte)?..].fill(0);
        }
        Ok(())
    }

    /// The blocks with the bytes of the block that starts latest where they overlap. The blocks are
    /// put in order with `replace`, so each later block cuts the earlier ones: a read of a damaged
    /// file has always shown it so. Each block shows only the bytes its row holds, as the read at
    /// 9dc10fe did: a null row shows nothing, and a short row shows its data and no zeros past it,
    /// so the bytes under them stay visible. Blocks that do not overlap are returned as they are.
    pub fn resolved(self) -> Result<Sequence<'a>> {
        if !self
            .blocks
            .windows(2)
            .any(|p| p[1].first_byte <= p[0].last_byte)
        {
            return Ok(self);
        }
        let mut resolved = Sequence::new(Vec::new());
        for block in self.blocks {
            if let Some(shown) = held_part(block)? {
                resolved = resolved.replace(shown)?;
            }
        }
        Ok(resolved)
    }

    /// The blocks that meet `first_byte..=last_byte`, clipped to it, in their order. A block inside
    /// the range is moved, not copied: only the blocks that reach out of it get a new source.
    pub fn clip(self, first_byte: u64, last_byte: u64) -> Result<Sequence<'a>> {
        query(first_byte, last_byte)?;
        let mut clipped = Vec::with_capacity(self.blocks.len());
        for block in self.blocks {
            if block.last_byte < first_byte || block.first_byte > last_byte {
                continue;
            }
            if block.first_byte >= first_byte && block.last_byte <= last_byte {
                clipped.push(block);
            } else if let Some(part) = block.clip(first_byte, last_byte)? {
                clipped.push(part);
            }
        }
        Ok(Sequence::new(clipped))
    }

    /// The sequence with `block` in it: every block that it overlaps gives up the bytes it covers,
    /// as `WorkingBlock::remove` says, and the result is in order of first byte.
    pub fn replace(&self, block: WorkingBlock<'a>) -> Result<Sequence<'a>> {
        let (first, last) = (block.first_byte, block.last_byte);
        let mut blocks = vec![block];
        for existing in &self.blocks {
            blocks.extend(existing.remove(first, last)?);
        }
        blocks.sort_by_key(|b| b.first_byte);
        Ok(Sequence::new(blocks))
    }
}

/// A change to the rows of a file.
pub enum Change<'a> {
    /// A block with no row, to insert with the bytes its source holds.
    Insert(WorkingBlock<'a>),
    /// Row `row` takes the range of `block`, and keeps the bytes its source holds.
    Trim { row: i64, block: WorkingBlock<'a> },
    /// A row that no block keeps.
    Delete(i64),
    /// Rows that no block keeps, each of which a cut covers whole: their ids are all that is held,
    /// so a cut of many blocks holds eight bytes for each one it erases, not a block.
    Deletes(Vec<i64>),
}

/// Bytes of a write that go into a stored row, `offset` bytes from the start of its data.
pub struct InPlace<'a> {
    pub row: i64,
    pub offset: u64,
    pub data: &'a [u8],
}

/// What a change does to the rows of a file, and the room it needs. The plan is made under the
/// writer's lock from the rows as they are then.
pub enum Plan<'a> {
    /// The write overwrites stored bytes where they lie. No row is added, cut or removed.
    InPlace {
        reserve: u64,
        parts: Vec<InPlace<'a>>,
    },
    /// The changes that make the rows match the file.
    Blocks {
        reserve: u64,
        changes: Vec<Change<'a>>,
    },
}

impl Plan<'_> {
    /// The room the store reserves before it applies the plan: the bytes it stores, and those of
    /// the blocks it rewrites.
    pub fn reserve(&self) -> u64 {
        match self {
            Plan::InPlace { reserve, .. } | Plan::Blocks { reserve, .. } => *reserve,
        }
    }
}

/// Plans a write of `data` at `offset` in a file of `size` bytes. `fetch(from, to)` gives the
/// blocks that overlap `from..to`, in order of their first byte. It is called only when the write
/// starts inside the file: a sound image holds no block past its end, so a write past the end
/// searches nothing.
pub fn plan_write<'a>(
    size: u64,
    offset: u64,
    data: &'a [u8],
    fetch: impl FnOnce(u64, u64) -> Result<Vec<WorkingBlock<'a>>>,
) -> Result<Plan<'a>> {
    if data.is_empty() {
        return Ok(Plan::InPlace {
            reserve: 0,
            parts: Vec::new(),
        });
    }
    let end = match offset.checked_add(data.len() as u64) {
        Some(end) if end <= MAX_SIZE => end,
        _ => return refuse(libc::EFBIG),
    };
    let existing = if offset < size {
        fetch(offset, end)?
    } else {
        Vec::new()
    };
    if offset < size
        && let Some(parts) = in_place(&existing, offset, end, data)?
    {
        return Ok(Plan::InPlace {
            reserve: data.len() as u64,
            parts,
        });
    }

    let rows = Rows::of(&existing);
    let mut sequence = Sequence::new(existing);
    let mut at = offset;
    for part in data.chunks(BLOCK_SIZE) {
        let part_end = at + part.len() as u64;
        let block = WorkingBlock::new(
            None,
            at,
            part_end - 1,
            Box::new(MemoryDataSource::new(part)),
        )?;
        sequence = sequence.replace(block)?;
        at = part_end;
    }
    let (changes, rewritten) = rows.changes(sequence)?;
    Ok(Plan::Blocks {
        reserve: data.len() as u64 + rewritten,
        changes,
    })
}

/// Plans the removal of `from..to`. `existing` are the blocks that reach out of the range, and
/// `covered` the ids of the rows that lie inside it: those are erased, and never made into blocks.
pub fn plan_cut<'a>(
    existing: &[WorkingBlock<'a>],
    covered: Vec<i64>,
    from: u64,
    to: u64,
) -> Result<Plan<'a>> {
    if from >= to {
        if !covered.is_empty() {
            return damaged(format!("rows {covered:?} lie in an empty range"));
        }
        return Ok(Plan::Blocks {
            reserve: 0,
            changes: Vec::new(),
        });
    }
    let rows = Rows::of(existing);
    let mut pieces = Vec::new();
    for block in existing {
        pieces.extend(block.remove(from, to - 1)?);
    }
    let (mut changes, rewritten) = rows.changes(Sequence::new(pieces))?;
    if !covered.is_empty() {
        changes.push(Change::Deletes(covered));
    }
    Ok(Plan::Blocks {
        reserve: rewritten,
        changes,
    })
}

/// The rows that a change starts from, by id, with their range and the bytes they hold.
struct Rows {
    by_id: BTreeMap<i64, Row>,
}

#[derive(Clone, Copy)]
struct Row {
    first: u64,
    last: u64,
    held: u64,
}

impl Rows {
    fn of(blocks: &[WorkingBlock<'_>]) -> Self {
        let by_id = blocks
            .iter()
            .filter_map(|block| {
                let id = block.id?;
                let held = match block.source.kind() {
                    Kind::Stored { held, .. } => held,
                    Kind::Bytes(_) | Kind::Zeros => 0,
                };
                let row = Row {
                    first: block.first_byte,
                    last: block.last_byte,
                    held,
                };
                Some((id, row))
            })
            .collect();
        Self { by_id }
    }

    /// The changes that turn these rows into `sequence`, and the bytes the changes rewrite. A row
    /// that a block of the sequence keeps is trimmed when its range changed, and the blocks with no
    /// row are inserted; a row that no block keeps is deleted. The bytes rewritten are those of the
    /// rows that some block of the sequence is made of, other than whole: a row that is deleted
    /// after its bytes were moved into other blocks counts too.
    fn changes<'a>(&self, sequence: Sequence<'a>) -> Result<(Vec<Change<'a>>, u64)> {
        let mut changes = Vec::new();
        let mut kept = BTreeSet::new();
        let mut cut = BTreeSet::new();
        for block in sequence.blocks {
            let unchanged = block.id.is_some_and(|id| {
                self.by_id
                    .get(&id)
                    .is_some_and(|row| row.first == block.first_byte && row.last == block.last_byte)
            });
            if let Kind::Stored { row, .. } = block.source.kind()
                && !unchanged
            {
                cut.insert(row);
            }
            match block.id {
                Some(id) if unchanged => {
                    kept.insert(id);
                }
                Some(id) => {
                    kept.insert(id);
                    changes.push(Change::Trim { row: id, block });
                }
                None => changes.push(Change::Insert(block)),
            }
        }
        let mut rewritten = 0;
        for row in &cut {
            match self.by_id.get(row) {
                Some(known) => rewritten += known.held,
                None => {
                    return damaged(format!(
                        "a block is made of row {row}, which is not a row that the change starts from"
                    ));
                }
            }
        }
        for &id in self.by_id.keys() {
            if !kept.contains(&id) {
                changes.push(Change::Delete(id));
            }
        }
        Ok((changes, rewritten))
    }
}

/// The parts of `data`, written at `from`, that lie over stored bytes: only when rows that hold
/// their whole range cover all of `from..to`, end to end, with no two of them overlapping. Nothing
/// else qualifies. A byte with no block, a block of zeros, and a row that holds less than its range
/// are cut as any change, and blocks that overlap are damage: a write over them is never in place,
/// whatever they hold.
fn in_place<'a>(
    existing: &[WorkingBlock<'a>],
    from: u64,
    to: u64,
    data: &'a [u8],
) -> Result<Option<Vec<InPlace<'a>>>> {
    if existing
        .windows(2)
        .any(|p| p[1].first_byte <= p[0].last_byte)
    {
        return Ok(None);
    }
    let mut parts = Vec::new();
    let mut next = from;
    for block in existing {
        if next >= to {
            break;
        }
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

/// The number of bytes in `first..=last`, the range of a row. A row that SQL could not hold is
/// damage; a row past `MAX_SIZE` is not, as the triggers accept it.
fn range_len(first: u64, last: u64) -> Result<u64> {
    if first > last || last > MAX_ROW {
        return damaged(format!(
            "block {first}..={last} is not a range that SQL holds"
        ));
    }
    Ok(last - first + 1)
}

/// A range that a row can hold, which is the range a block or a read works on. The writes check
/// the largest file themselves, before they ask for a range.
fn query(first: u64, last: u64) -> Result<()> {
    if first > last || last > MAX_ROW {
        return refuse(libc::EINVAL);
    }
    Ok(())
}

/// The part of a block that a read shows over the blocks before it: the bytes its row holds, from
/// its first byte. Null data shows nothing, and zeros past the data of a short row show nothing
/// either: the read at 9dc10fe wrote only the bytes a row held, so what lies under them still shows.
fn held_part<'a>(block: WorkingBlock<'a>) -> Result<Option<WorkingBlock<'a>>> {
    let size = block.last_byte - block.first_byte + 1;
    match block.source.kind() {
        Kind::Zeros => Ok(None),
        Kind::Stored { held, .. } => match held.min(size) {
            0 => Ok(None),
            shown if shown == size => Ok(Some(block)),
            shown => block.clip(block.first_byte, block.first_byte + shown - 1),
        },
        Kind::Bytes(_) => Ok(Some(block)),
    }
}

/// The positions in a slice of the bytes `first..to`, where the slice starts at byte `base`.
fn span(first: u64, to: u64, base: u64) -> Result<(usize, usize)> {
    Ok((index(first - base)?, index(to - base)?))
}

/// Checks that `out` is exactly `size` bytes, the size of the source that fills it.
fn sized(out: &[u8], size: u64) -> Result<()> {
    if out.len() as u64 != size {
        return refuse(libc::EINVAL);
    }
    Ok(())
}

/// The end of `offset..offset + size` within a source of `total` bytes. An error when the range
/// does not fit in it.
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

    /// The bytes of a source, read through `reader`.
    fn read_all(source: &dyn DataSource<'_>, reader: &mut Reader<'_>) -> Vec<u8> {
        let mut out = vec![0; source.size() as usize];
        source.read_into(reader, &mut out).unwrap();
        out
    }

    /// The bytes of a block, read through `conn`.
    fn bytes(block: &WorkingBlock, conn: &Connection) -> Vec<u8> {
        read_all(&*block.source, &mut Reader::new(conn))
    }

    /// The bytes of `first..=last` in `sequence`, read through `conn`.
    fn sequence_bytes(sequence: &Sequence, conn: &Connection, first: u64, last: u64) -> Vec<u8> {
        let mut out = vec![0; (last - first + 1) as usize];
        sequence
            .concrete_data_into(&mut Reader::new(conn), first, last, &mut out)
            .unwrap();
        out
    }

    /// A block of row `id` holding `first..=last`, with its data (or zeros when `held` is None).
    fn stored<'a>(id: i64, first: u64, last: u64, held: Option<u64>) -> WorkingBlock<'a> {
        WorkingBlock::stored(id, first, last, held).unwrap()
    }

    /// The changes as (what, row, first, last), in order.
    fn parts(changes: &[Change<'_>]) -> Vec<(&'static str, Option<i64>, u64, u64)> {
        changes
            .iter()
            .flat_map(|c| match c {
                Change::Insert(b) => vec![("insert", b.id, b.first_byte, b.last_byte)],
                Change::Trim { row, block } => {
                    vec![("trim", Some(*row), block.first_byte, block.last_byte)]
                }
                Change::Delete(row) => vec![("delete", Some(*row), 0, 0)],
                Change::Deletes(rows) => rows
                    .iter()
                    .map(|row| ("delete", Some(*row), 0, 0))
                    .collect(),
            })
            .collect()
    }

    fn changes_of(plan: Plan<'_>) -> Vec<Change<'_>> {
        match plan {
            Plan::Blocks { changes, .. } => changes,
            Plan::InPlace { .. } => panic!("the write was planned in place"),
        }
    }

    #[test]
    fn memory_source_reads_and_slices_the_bytes_it_borrows() {
        let conn = database(&[]);
        let mut reader = Reader::new(&conn);
        let data = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9];
        let source = MemoryDataSource::new(&data);
        assert_eq!(source.size(), 10);

        assert_eq!(read_all(&source, &mut reader), data);

        let sliced = source.slice(2, 5).unwrap();
        assert_eq!(read_all(&*sliced, &mut reader), [2, 3, 4, 5, 6]);
        assert!(source.slice(6, 5).is_err());
    }

    #[test]
    fn zero_source_writes_zeros_past_one_chunk() {
        let conn = database(&[]);
        let mut reader = Reader::new(&conn);
        let source = ZeroDataSource::new(10_000);
        assert_eq!(read_all(&source, &mut reader), vec![0; 10_000]);

        let sliced = source.slice(5, 10).unwrap();
        assert_eq!(sliced.size(), 10);
        assert!(source.slice(9_995, 10).is_err());
    }

    #[test]
    fn sqlite_source_reads_its_window_and_the_held_bytes_then_zeros() {
        let conn = database(&[(1, b"0123456789")]);
        let mut reader = Reader::new(&conn);
        let source = SqliteDataSource::new(1, 3, 7, 4);
        assert_eq!(read_all(&source, &mut reader), b"3456");

        let sliced = SqliteDataSource::new(1, 0, 10, 10).slice(3, 4).unwrap();
        assert_eq!(read_all(&*sliced, &mut reader), b"3456");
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
        assert_eq!(read_all(&short, &mut reader), b"89\0\0\0");

        // A row that says it holds more than it does is damage.
        let lying = SqliteDataSource::new(1, 8, 5, 5);
        let mut out = vec![0; 5];
        assert!(lying.read_into(&mut reader, &mut out).is_err());
    }

    #[test]
    fn a_block_refuses_a_source_of_another_size_but_carries_a_short_row() {
        let data = [1u8; 4];
        assert!(WorkingBlock::new(None, 0, 4, Box::new(MemoryDataSource::new(&data))).is_err());
        assert!(WorkingBlock::new(None, 5, 4, Box::new(MemoryDataSource::new(&data))).is_err());
        // A row shorter than its range is kept: it is a block like any other.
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

    /// A short row reads its data and zeros: cut, the part before keeps the row, and the part
    /// after it reads zeros.
    #[test]
    fn a_short_block_is_cut_and_reads_zeros_past_its_data() {
        let conn = database(&[(1, b"0123")]);
        let block = WorkingBlock::stored(1, 0, 9, Some(4)).unwrap();
        assert_eq!(bytes(&block, &conn), b"0123\0\0\0\0\0\0");

        let kept = block.remove(2, 3).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!((kept[0].id, kept[0].last_byte), (Some(1), 1));
        assert_eq!(bytes(&kept[0], &conn), b"01");
        assert_eq!(
            (kept[1].id, kept[1].first_byte, kept[1].last_byte),
            (None, 4, 9)
        );
        assert_eq!(bytes(&kept[1], &conn), vec![0; 6]);
    }

    /// A part keeps the row only when it is the whole block: a part of a row is a block of its own.
    #[test]
    fn clip_keeps_the_row_only_of_the_whole_block() {
        let conn = database(&[(1, b"0123456789")]);
        let block = stored(1, 5, 14, Some(10));

        assert!(block.clip(20, 30).unwrap().is_none());

        let whole = block.clip(0, 20).unwrap().unwrap();
        assert_eq!(
            parts_of(std::slice::from_ref(&whole)),
            vec![(Some(1), 5, 14)]
        );

        let part = block.clip(10, 20).unwrap().unwrap();
        assert_eq!((part.id, part.first_byte, part.last_byte), (None, 10, 14));
        assert_eq!(bytes(&part, &conn), b"56789");

        let part = block.clip(12, 26).unwrap().unwrap();
        assert_eq!((part.id, part.first_byte, part.last_byte), (None, 12, 14));
        assert_eq!(bytes(&part, &conn), b"789");
    }

    /// Blocks are clipped together, and each keeps its place in the order.
    #[test]
    fn sequence_clip_keeps_the_blocks_that_meet_the_range() {
        let conn = database(&[(1, b"abcdefghijk"), (2, b"lmnopq"), (3, b"rstuvwxyz")]);
        let sequence = Sequence::new(vec![
            stored(1, 0, 10, Some(11)),
            stored(2, 11, 16, Some(6)),
            stored(3, 17, 25, Some(9)),
        ]);
        let clipped = sequence.clip(10, 20).unwrap();
        assert_eq!(
            parts_of(&clipped.blocks),
            vec![(None, 10, 10), (Some(2), 11, 16), (None, 17, 20)]
        );
        assert_eq!(bytes(&clipped.blocks[0], &conn), b"k");
        assert_eq!(bytes(&clipped.blocks[1], &conn), b"lmnopq");
        assert_eq!(bytes(&clipped.blocks[2], &conn), b"rstu");
    }

    /// Holes within the range, and at either end of it, are zeros.
    #[test]
    fn sequence_concrete_data_fills_the_holes_of_its_range_with_zeros() {
        let conn = database(&[(1, b"abc"), (2, b"def")]);
        let sequence = Sequence::new(vec![stored(1, 0, 2, Some(3)), stored(2, 5, 7, Some(3))]);
        assert_eq!(sequence_bytes(&sequence, &conn, 0, 7), b"abc\0\0def");
        assert_eq!(sequence_bytes(&sequence, &conn, 1, 9), b"bc\0\0def\0\0");
    }

    /// Two damaged blocks that hold one byte: the block that starts latest holds it, as a read
    /// always showed it. The earlier block keeps the bytes before the later one.
    #[test]
    fn a_later_block_wins_where_two_damaged_blocks_overlap() {
        let conn = database(&[(1, b"0123456789"), (2, b"abcdefghij")]);
        let sequence = Sequence::new(vec![stored(1, 0, 9, Some(10)), stored(2, 5, 14, Some(10))])
            .resolved()
            .unwrap();
        assert_eq!(sequence_bytes(&sequence, &conn, 0, 14), b"01234abcdefghij");
        assert_eq!(sequence_bytes(&sequence, &conn, 3, 7), b"34abc");
    }

    /// A null row that starts later shows nothing: the bytes under it are the earlier row's, as
    /// the read at 9dc10fe showed them. Zeros come only where no row holds anything.
    #[test]
    fn a_later_null_row_shows_nothing_over_the_row_under_it() {
        let conn = database(&[(1, b"0123456789")]);
        let sequence = Sequence::new(vec![stored(1, 0, 9, Some(10)), stored(2, 5, 14, None)])
            .resolved()
            .unwrap();
        assert_eq!(parts_of(&sequence.blocks), vec![(Some(1), 0, 9)]);
        assert_eq!(
            sequence_bytes(&sequence, &conn, 0, 14),
            b"0123456789\0\0\0\0\0"
        );
    }

    /// A short row that starts later shows the bytes it holds, and the earlier row's bytes after
    /// them: the zeros past its data do not hide them, as the read at 9dc10fe did not write them.
    #[test]
    fn a_later_short_row_shows_its_data_and_the_bytes_under_the_rest() {
        let conn = database(&[(1, b"0123456789"), (2, b"ab")]);
        let sequence = Sequence::new(vec![stored(1, 0, 9, Some(10)), stored(2, 5, 14, Some(2))])
            .resolved()
            .unwrap();
        assert_eq!(
            parts_of(&sequence.blocks),
            vec![(Some(1), 0, 4), (None, 5, 6), (None, 7, 9)]
        );
        assert_eq!(
            sequence_bytes(&sequence, &conn, 0, 14),
            b"01234ab789\0\0\0\0\0"
        );
    }

    /// Three rows, two of them starting at byte 5: a null row and a short row. The null row shows
    /// nothing whichever of the two comes first in the list, so the result does not depend on how
    /// the rows of one start are ordered.
    #[test]
    fn three_rows_with_one_null_and_two_starting_at_the_same_byte() {
        let conn = database(&[(1, b"0123456789"), (3, b"XY")]);
        let orders = [
            vec![
                stored(1, 0, 9, Some(10)),
                stored(2, 5, 14, None),
                stored(3, 5, 6, Some(2)),
            ],
            vec![
                stored(1, 0, 9, Some(10)),
                stored(3, 5, 6, Some(2)),
                stored(2, 5, 14, None),
            ],
        ];
        for (n, blocks) in orders.into_iter().enumerate() {
            let sequence = Sequence::new(blocks).resolved().unwrap();
            assert_eq!(
                parts_of(&sequence.blocks),
                vec![(Some(1), 0, 4), (Some(3), 5, 6), (None, 7, 9)],
                "order {n}"
            );
            assert_eq!(
                sequence_bytes(&sequence, &conn, 0, 14),
                b"01234XY789\0\0\0\0\0",
                "order {n}"
            );
        }
    }

    /// A later block in the middle of an earlier one cuts it: the earlier one keeps both of its
    /// ends, and the later one holds the bytes it covers.
    #[test]
    fn resolved_keeps_both_ends_of_a_block_that_a_later_one_lies_in() {
        let conn = database(&[(1, b"0123456789abcdefghij"), (2, b"XY")]);
        let sequence = Sequence::new(vec![stored(1, 0, 19, Some(20)), stored(2, 5, 6, Some(2))])
            .resolved()
            .unwrap();
        assert_eq!(
            parts_of(&sequence.blocks),
            vec![(Some(1), 0, 4), (Some(2), 5, 6), (None, 7, 19)]
        );
        assert_eq!(
            sequence_bytes(&sequence, &conn, 0, 19),
            b"01234XY789abcdefghij"
        );
    }

    /// Blocks that do not overlap are returned as they are: nothing is cut or copied.
    #[test]
    fn resolved_returns_sound_blocks_unchanged() {
        let sequence = Sequence::new(vec![stored(1, 0, 9, Some(10)), stored(2, 10, 19, None)]);
        let resolved = sequence.resolved().unwrap();
        assert_eq!(
            parts_of(&resolved.blocks),
            vec![(Some(1), 0, 9), (Some(2), 10, 19)]
        );
    }

    /// A stored row may hold a range past `MAX_SIZE`, as the triggers allow it. It is a block, its
    /// bytes read as they are stored, and a part of it keeps its bytes too.
    #[test]
    fn a_row_past_the_largest_file_is_a_block_and_reads_as_stored() {
        let conn = database(&[(1, b"0123456789")]);
        let block = stored(1, MAX_SIZE - 5, MAX_SIZE + 4, Some(10));
        assert_eq!(bytes(&block, &conn), b"0123456789");
        let kept = block.remove(MAX_SIZE - 3, MAX_SIZE - 1).unwrap();
        assert_eq!(
            parts_of(&kept),
            vec![
                (Some(1), MAX_SIZE - 5, MAX_SIZE - 4),
                (None, MAX_SIZE, MAX_SIZE + 4)
            ]
        );
        assert_eq!(bytes(&kept[0], &conn), b"01");
        assert_eq!(bytes(&kept[1], &conn), b"56789");
    }

    /// A new block takes its range from the blocks it overlaps: the first of them is cut, and the
    /// block keeps its row.
    #[test]
    fn sequence_replace_cuts_the_blocks_it_covers() {
        let conn = database(&[(1, b"abcdefghijk"), (2, b"lmnopq")]);
        let sequence = Sequence::new(vec![stored(1, 0, 10, Some(11)), stored(2, 11, 16, Some(6))]);
        let new = WorkingBlock::new(None, 8, 10, Box::new(MemoryDataSource::new(b"XXX"))).unwrap();
        let replaced = sequence.replace(new).unwrap();
        assert_eq!(
            parts_of(&replaced.blocks),
            vec![(Some(1), 0, 7), (None, 8, 10), (Some(2), 11, 16)]
        );
        assert_eq!(bytes(&replaced.blocks[0], &conn), b"abcdefgh");
        assert_eq!(bytes(&replaced.blocks[1], &conn), b"XXX");
        assert_eq!(bytes(&replaced.blocks[2], &conn), b"lmnopq");
    }

    #[test]
    fn remove_gives_up_the_row_to_one_part_only() {
        let conn = database(&[(1, b"0123456789")]);
        let block = stored(1, 5, 14, Some(10));

        // Outside the block: the block itself.
        let kept = block.remove(0, 4).unwrap();
        assert_eq!(parts_of(&kept), vec![(Some(1), 5, 14)]);

        // Covering the block: nothing is left.
        assert!(block.remove(5, 14).unwrap().is_empty());

        // Cut at the left: the right part is the only part, so it keeps the row.
        let kept = block.remove(3, 7).unwrap();
        assert_eq!(parts_of(&kept), vec![(Some(1), 8, 14)]);

        // Cut at the right: the left part keeps the row.
        let kept = block.remove(12, 14).unwrap();
        assert_eq!(
            (kept[0].id, kept[0].first_byte, kept[0].last_byte),
            (Some(1), 5, 11)
        );
        assert_eq!(bytes(&kept[0], &conn), b"0123456");

        // A hole inside: the left part keeps the row, the right part is new.
        let kept = block.remove(7, 10).unwrap();
        assert_eq!(kept.len(), 2);
        assert_eq!(
            (kept[0].id, kept[0].first_byte, kept[0].last_byte),
            (Some(1), 5, 6)
        );
        assert_eq!(bytes(&kept[0], &conn), b"01");
        assert_eq!(
            (kept[1].id, kept[1].first_byte, kept[1].last_byte),
            (None, 11, 14)
        );
        assert_eq!(bytes(&kept[1], &conn), b"6789");
    }

    fn parts_of(blocks: &[WorkingBlock<'_>]) -> Vec<(Option<i64>, u64, u64)> {
        blocks
            .iter()
            .map(|b| (b.id, b.first_byte, b.last_byte))
            .collect()
    }

    /// A write past the end of the file searches nothing and plans one new block.
    #[test]
    fn a_write_past_the_end_searches_nothing() {
        let searches = Cell::new(0);
        let data = [7u8; 4096];
        let plan = plan_write(8192, 8192, &data, |_, _| {
            searches.set(searches.get() + 1);
            Ok(Vec::new())
        })
        .unwrap();
        assert_eq!(searches.get(), 0);
        assert_eq!(
            parts(&changes_of(plan)),
            vec![("insert", None, 8192, 8192 + 4095)]
        );
    }

    #[test]
    fn an_empty_write_plans_nothing_and_searches_nothing() {
        let searches = Cell::new(0);
        let plan = plan_write(10, 3, &[], |_, _| {
            searches.set(searches.get() + 1);
            Ok(Vec::new())
        })
        .unwrap();
        assert_eq!(searches.get(), 0);
        assert!(matches!(plan, Plan::InPlace { parts, .. } if parts.is_empty()));
    }

    #[test]
    fn a_write_past_the_largest_file_is_refused() {
        let data = [0u8; 2];
        let plan = plan_write(0, MAX_SIZE - 1, &data, |_, _| Ok(Vec::new()));
        assert!(plan.is_err());
    }

    /// Stored bytes that cover the whole write are overwritten where they lie, row by row, with the
    /// part of the write that falls in each. The reserve is the bytes stored.
    #[test]
    fn a_write_over_stored_bytes_is_planned_in_place() {
        let data: Vec<u8> = (100..110).collect();
        let fetched = Cell::new(0);
        let plan = plan_write(30, 5, &data, |from, to| {
            fetched.set(fetched.get() + 1);
            assert_eq!((from, to), (5, 15));
            Ok(vec![stored(1, 0, 9, Some(10)), stored(2, 10, 19, Some(10))])
        })
        .unwrap();
        assert_eq!(fetched.get(), 1);
        let Plan::InPlace { reserve, parts } = plan else {
            panic!("planned as blocks, not in place");
        };
        assert_eq!(reserve, 10);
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

    /// The offset in a row counts from its data, not from its range, and a view of a row keeps
    /// that view.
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
        let plan = plan_write(40, 22, &data, |_, _| Ok(vec![window])).unwrap();
        let Plan::InPlace { parts, .. } = plan else {
            panic!("planned as blocks, not in place");
        };
        assert_eq!((parts[0].row, parts[0].offset), (4, 6 + 2));
    }

    /// A row that holds more than its range is never overwritten in place: its extra bytes are not
    /// the file's, and the write is cut.
    #[test]
    fn a_long_row_is_not_written_in_place_and_its_tail_is_read_from_it() {
        let conn = database(&[(1, b"0123456789abcdefghijklmno")]);
        let data = [b'X'; 12];
        let long = WorkingBlock::stored(1, 0, 19, Some(25)).unwrap();
        let plan = plan_write(20, 4, &data, |_, _| Ok(vec![long])).unwrap();
        let changes = changes_of(plan);
        assert_eq!(
            parts(&changes),
            vec![
                ("trim", Some(1), 0, 3),
                ("insert", None, 4, 15),
                ("insert", None, 16, 19),
            ]
        );
        // The tail is the row's bytes from 16, read before the row is trimmed.
        let Change::Insert(tail) = &changes[2] else {
            panic!("the tail is not an insert");
        };
        assert_eq!(bytes(tail, &conn), b"ghij");
    }

    /// Zeros, a hole, and a write that runs past the end are not overwritten in place: they are cut
    /// as any change.
    #[test]
    fn a_write_that_is_not_over_stored_bytes_is_cut_not_overwritten() {
        let data = [1u8; 4];
        // Zeros.
        let plan = plan_write(10, 2, &data, |_, _| Ok(vec![stored(1, 0, 9, None)])).unwrap();
        assert!(matches!(plan, Plan::Blocks { .. }));
        // A hole after the first block.
        let plan = plan_write(30, 8, &data, |_, _| Ok(vec![stored(1, 0, 9, Some(10))])).unwrap();
        assert!(matches!(plan, Plan::Blocks { .. }));
        // Past the end of the file: the bytes beyond it have no block.
        let plan =
            plan_write(10, 8, &[2u8; 6], |_, _| Ok(vec![stored(1, 0, 9, Some(10))])).unwrap();
        assert!(matches!(plan, Plan::Blocks { .. }));
    }

    /// A write over a row that holds less than its range is cut: the row keeps the part before the
    /// write, the new bytes are a block of their own, and the part after reads zeros, written as
    /// bytes when they are stored.
    #[test]
    fn a_write_over_a_short_block_is_cut_not_refused() {
        let conn = database(&[(1, b"0123")]);
        let data = [1u8; 4];
        let plan = plan_write(10, 2, &data, |_, _| Ok(vec![stored(1, 0, 9, Some(4))])).unwrap();
        let changes = changes_of(plan);
        assert_eq!(
            parts(&changes),
            vec![
                ("trim", Some(1), 0, 1),
                ("insert", None, 2, 5),
                ("insert", None, 6, 9),
            ]
        );
        let Change::Insert(tail) = &changes[2] else {
            panic!("the tail is not an insert");
        };
        assert!(matches!(tail.source.kind(), Kind::Stored { held: 0, .. }));
        assert_eq!(bytes(tail, &conn), vec![0; 4]);
    }

    /// A write inside a null block: the row before keeps the null, the new bytes are new, and the
    /// tail has no row and is zeros, which the store keeps as null.
    #[test]
    fn a_write_inside_a_null_block_leaves_a_tail_with_no_row_that_is_zeros() {
        let data = [1u8; 4];
        let plan = plan_write(10, 2, &data, |_, _| Ok(vec![stored(1, 0, 9, None)])).unwrap();
        let changes = changes_of(plan);
        assert_eq!(
            parts(&changes),
            vec![
                ("trim", Some(1), 0, 1),
                ("insert", None, 2, 5),
                ("insert", None, 6, 9),
            ]
        );
        let Change::Trim { block, .. } = &changes[0] else {
            panic!("the head is not a trim");
        };
        assert!(matches!(block.source.kind(), Kind::Zeros));
        let Change::Insert(tail) = &changes[2] else {
            panic!("the tail is not an insert");
        };
        assert!(matches!(tail.source.kind(), Kind::Zeros));
        let Change::Insert(new) = &changes[1] else {
            panic!("the new bytes are not an insert");
        };
        assert!(matches!(new.source.kind(), Kind::Bytes(b) if b == &data[..]));
    }

    /// A write inside stored rows that are not in place: the first piece of each row keeps it, the
    /// others are inserted, and the rows it does not reach are left as they are. The reserve is the
    /// bytes stored and the bytes of the rows that are cut.
    #[test]
    fn a_write_inside_rows_keeps_the_first_piece_of_each_and_reserves_what_it_cuts() {
        let data = [b'X'; 12];
        let plan = plan_write(30, 4, &data, |_, _| {
            Ok(vec![
                stored(1, 0, 9, Some(10)),
                stored(2, 10, 19, None),
                stored(3, 20, 29, Some(10)),
            ])
        })
        .unwrap();
        assert_eq!(plan.reserve(), 12 + 10);
        assert_eq!(
            parts(&changes_of(plan)),
            vec![
                ("trim", Some(1), 0, 3),
                ("insert", None, 4, 15),
                ("trim", Some(2), 16, 19),
            ]
        );
    }

    /// A block the write covers whole is removed, and the row it has is deleted.
    #[test]
    fn a_write_that_covers_a_block_removes_its_row() {
        let data = [b'Z'; 20];
        let plan = plan_write(30, 2, &data, |_, _| {
            Ok(vec![
                stored(1, 0, 9, Some(10)),
                stored(2, 10, 19, None),
                stored(3, 20, 29, Some(10)),
            ])
        })
        .unwrap();
        assert_eq!(
            parts(&changes_of(plan)),
            vec![
                ("trim", Some(1), 0, 1),
                ("insert", None, 2, 21),
                ("trim", Some(3), 22, 29),
                ("delete", Some(2), 0, 0),
            ]
        );
    }

    /// Overlapping rows (damage) are never written in place, even when they cover the write. Each is
    /// cut by `remove`, and the write is planned as any other.
    #[test]
    fn overlapping_rows_are_cut_and_never_written_in_place() {
        let data = [b'Y'; 2];
        let plan = plan_write(15, 2, &data, |_, _| {
            Ok(vec![stored(1, 0, 9, Some(10)), stored(2, 5, 14, Some(10))])
        })
        .unwrap();
        assert_eq!(
            parts(&changes_of(plan)),
            vec![
                ("trim", Some(1), 0, 1),
                ("insert", None, 2, 3),
                ("insert", None, 4, 9),
            ]
        );
    }

    /// A cut that covers rows whole holds them as ids, in one change: it needs no block for them.
    #[test]
    fn a_cut_holds_the_rows_it_covers_whole_as_ids() {
        let existing = vec![stored(1, 0, 9, Some(10))];
        let plan = plan_cut(&existing, vec![2, 3], 10, 30).unwrap();
        assert_eq!(plan.reserve(), 0);
        assert!(matches!(
            &changes_of(plan)[..],
            [Change::Deletes(ids)] if ids == &[2, 3]
        ));
    }

    /// A cut takes the range away: the row it covers is deleted, and the one it cuts is trimmed.
    #[test]
    fn a_cut_deletes_what_it_covers_and_trims_what_it_cuts() {
        let existing = vec![stored(1, 0, 9, Some(10)), stored(2, 10, 19, None)];
        let plan = plan_cut(&existing, Vec::new(), 0, 16).unwrap();
        assert_eq!(plan.reserve(), 0);
        assert_eq!(
            parts(&changes_of(plan)),
            vec![("trim", Some(2), 16, 19), ("delete", Some(1), 0, 0)]
        );
    }

    /// A write into a block covered in place reserves what it stores, and no more.
    #[test]
    fn an_in_place_write_reserves_only_what_it_stores() {
        let data = [1u8; 4];
        let plan = plan_write(10, 0, &data, |_, _| Ok(vec![stored(1, 0, 9, Some(10))])).unwrap();
        assert_eq!(plan.reserve(), 4);
        assert!(matches!(plan, Plan::InPlace { .. }));
    }

    /// A write longer than a block is planned in blocks of the block size.
    #[test]
    fn a_long_write_is_planned_in_blocks_of_the_block_size() {
        let data = vec![1u8; BLOCK_SIZE + 1];
        let plan = plan_write(0, 0, &data, |_, _| Ok(Vec::new())).unwrap();
        let changes = changes_of(plan);
        assert_eq!(
            parts(&changes),
            vec![
                ("insert", None, 0, BLOCK_SIZE as u64 - 1),
                ("insert", None, BLOCK_SIZE as u64, BLOCK_SIZE as u64),
            ]
        );
        let Change::Insert(second) = &changes[1] else {
            panic!("not an insert");
        };
        assert_eq!(bytes(second, &database(&[])), vec![1]);
    }
}
