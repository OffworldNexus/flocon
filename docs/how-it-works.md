# How it works

```mermaid
flowchart LR
  A[Programs on the host] --> K[Host kernel] -- FUSE --> F
  G[Programs in a VM] --> L[Guest kernel] -- virtio-fs --> F
  subgraph F[Flocon]
    P[Protocol] --> S[Store]
  end
  S --> D[(SQLite file)]
```

Both ways in speak the FUSE protocol. Only the transport differs: a device on the host, shared memory with a guest.

## The image

It is a normal SQLite database, with the tables of its model, which the engine is built on:

| Table | Content |
| --- | --- |
| `inode` | One row per file: its number, type, mode, owner, size and times. |
| `link` | One row per name: the directory, the name, the inode it leads to. A file without a name has none. |
| `block` | The data, by ranges as they were written: the bytes a block covers, and its data. |
| `xattr` | Extended attributes, ACLs included. |

A file's number is the row ID of its `inode`, so it has no limit of Flocon's own, and a new file takes the number SQLite
gives it. The number of links of a file and the parent of a directory are the rows of `link` that name it. The bytes a
file holds are the data of its `block` rows, and the column `inode.allocated` holds their sum.

A write is one block of its own, covering exactly the bytes it wrote, and a write above 1 MiB is cut into blocks of 1 MiB.
A block may be of any length: an image written with plain SQL is read as it is, and Flocon's own writes are only the ones
cut at 1 MiB. Blocks of a file never overlap. The triggers of the image refuse a block that would overlap another of its
file, or start before byte 0, whoever writes it. So the block that covers a byte is the last one that starts at or before
it, and a read finds it with one search of the index, whatever the length of the blocks. A later write, a hole or a
truncation that covers part of a block trims it, or splits it in two. A write over bytes that blocks already hold,
lying end to end with data and not zeros, is an overwrite: it changes those bytes where they lie, and adds, cuts or trims
no block. The bytes held do not change either, so the column `inode.allocated` stays as it was. A write that reaches past
those blocks, or into zeros, is cut as above. A write at or past the end of the file is an append: it adds its blocks
and cuts nothing, so it does not search the block table. A sound image has no block past the end of its file, and
`flocon check` reports one that has. A missing block is a hole, which reads as zeros. Erasing a file deletes its blocks
in batches of at most 8 MiB, then its row, and the foreign keys delete its names and attributes with it. A directory
that still holds names is never erased, since its names would go with it, and the names of its files with them: `flocon
check` reports a directory that holds names and has none. `flocon check` also reports blocks that overlap, and a block
that starts before byte 0.

The image has format 5. This version refuses an image of any other format, and changes nothing in it. An image of format 4
or earlier, such as those of Flocon 0.2.0, cannot be upgraded by this version: use the version that made it. An image of
a later format is for a newer version. `flocon upgrade` brings an image of format 5 or later to the current format, in one
transaction, as [upgrade](reference.md#upgrade) says; no change of format exists yet. A format 5 image made before the
triggers existed has none, and is refused as well.

## Writing

All changes go through one connection. Committing each one would cost several writes to the disk, so a transaction stays
open and collects them for up to a second. A crash loses that transaction at worst.

`fsync` commits it, then flushes SQLite's write-ahead log to the disk. Several `fsync` that arrive together share one
flush. When a flush fails, the disk may have lost what it was writing, so every later `fsync` fails too, and the
filesystem refuses further operations.

SQLite appends to its log in small unaligned pieces, which is slow on a busy disk. Flocon gathers up to 1 MiB
of them before it writes.

In the background, a thread copies the log back to the main file, and another erases deleted files and gives free space
back to the host.

### Planning a write

A write that changes the blocks of a file is planned before any row changes, under the writer's lock. The plan reads the
blocks that the write overlaps, and cuts the write into blocks of at most 1 MiB, placing each one over those blocks in
turn. What is left of each block it overlaps is then the plan's: the first piece of a block keeps the block's row, so the
row is trimmed to its new range, a row that no piece of it is left in is deleted, and the other pieces are inserted as
new blocks. Nothing is inserted, trimmed or deleted until the whole plan is made. The plan also says how much room the
write needs: the bytes it stores, and the bytes of the rows it cuts, which are rewritten. The room is reserved before the
write starts, so a write that cannot be stored is refused before it changes anything. A row that a write covers whole is
deleted, and needs no room. A cut of a range holds the rows it covers whole as ids only, so a truncation of many blocks
keeps no block of them in memory: only the rows that reach out of the range are read into the plan.

A write over bytes that rows already hold in full is the exception: it is planned in place, and writes those bytes where
they lie. A row whose data is longer than its range is not written in place, because its extra bytes are not the file's;
they are dropped when the row is trimmed.

When the plan is applied, the bytes it stores are read first, while the rows are still as they were, and then the rows
are deleted, trimmed and inserted, in that order. A trimmed row keeps the bytes it holds in its new range: a row shorter
than its range stays short, and its missing bytes read as zeros, as they did before.

Where two blocks of a damaged file overlap, which the triggers refuse but an image written without them may hold, a read
shows the bytes of the block that starts later. A null block shows nothing, and a short block shows only the bytes it
holds, so the bytes under them stay visible.

## Reading

Reads run in parallel on connections of their own. These only see committed data, so Flocon keeps the list of the files
changed by the open transaction, and reads those through the writing connection.

## Caches

The kernel, of the host or the guest, is the only user of the image. It is therefore allowed to remember everything:
names, missing names, attributes, data, and writes it has not sent yet. Most operations of a busy system never reach
Flocon.

Flocon itself keeps a fixed amount of database pages (`--cache`). It does not map the image in memory.

### Values derived in memory

The model stores no count of a directory's subdirectories: its link count is 2 plus these, derived from the rows.
Counting them on every read is slow, so Flocon keeps them in memory, under the lock that guards the commits. The listing
order of a directory is kept in memory too. Both are changed or forgotten only at a commit, and a reader uses a
remembered value only when it reads the committed state:

| Value | Kept for | Changed or forgotten | Limit | Memory (estimate) |
| --- | --- | --- | --- | --- |
| Subdirectories of each directory (`subdirs`) | Every directory with a subdirectory: its link count is 2 plus these | At each commit, with the transaction's own subdirectory changes | None: a reader needs the count of any directory, and a cap would need a second way to count | About 50 bytes per directory that has one |
| Order of a directory's names (`listings`) | Directories that were listed and have not changed since, so a listing resumes without sorting the directory again | Each directory a commit changed is forgotten, and read again when it is listed | 2^18, each listing charged one plus its names | About 20 MiB when full |

A value computed from a snapshot is remembered only if no commit came in during the read, so a commit can never leave a
stale value behind.

The memory figures are estimates: they are not measured.

### Bytes held

`inode.allocated` is the number of bytes the blocks of a file hold: the sum of the lengths of its `block` rows. It is a
column of the image, so `stat` reads it without adding up the blocks. The triggers of the image keep it: each block that
is added, removed or changed adds or takes away its bytes in the same transaction, so a write, a truncation, a hole, a
copy, an erasure and an SQL writer all count alike. An inode that is inserted takes the sum of the blocks it already has,
whatever count its writer gave it, and the blocks may come before their inode. The triggers take no count from the engine,
which writes the column no other way. `flocon check` compares it with the sum of the lengths of the blocks, and reports a
file where they differ. A change of a file whose column is negative is damage. A write, a hole, or a truncation of it is refused
before it is made, and so is one that leaves the column negative: the store stops, as after an error of the database, and
the change is not committed. A name is not a change of the blocks: a file with a negative column can still be unlinked,
renamed over, and erased, and its row goes away with it. A stop also drops the uncommitted changes, up to a second of them
and up to 12 MiB, as after any stop that leaves nothing to trust.

A writer that replaces a `block` row, with `insert or replace` or `update or replace` onto the id of an existing row, deletes
that row without its delete trigger, unless `recursive_triggers` is on: the bytes of the deleted row stay counted, and
`flocon check` reports the count too high. Flocon never replaces a row. With `recursive_triggers` on, the count holds.

## Deleted files

A file deleted while a program uses it must stay readable. The kernel tells Flocon which inodes it holds, and a file
without a name is erased when it is released, or at the next start if Flocon was killed before.
