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
| `block` | The data, by pieces of 64 KiB: the bytes a piece covers, and its data. |
| `xattr` | Extended attributes, ACLs included. |

A file's number is the row ID of its `inode`, so it has no limit of Flocon's own, and a new file takes the number SQLite
gives it. The number of links of a file and the parent of a directory are the rows of `link` that name it. The bytes a
file holds are the data of its `block` rows.

A block is one piece of 64 KiB of a file, at the position its `first_byte` gives. Its data may be shorter than the piece:
what is missing at its end reads as zeros, so a small file takes little space. A missing block is a hole. Erasing a
file deletes its blocks in batches, then its row, and the foreign keys delete its names and attributes with it. A directory
that still holds names is never erased, since its names would go with it, and the names of its files with them: `flocon
check` reports a directory that holds names and has none.

The image has format 3. An image of any other format, such as those of Flocon 0.2.0, is refused: there is no migration.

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

## Reading

Reads run in parallel on connections of their own. These only see committed data, so Flocon keeps the list of the files
changed by the open transaction, and reads those through the writing connection.

## Caches

The kernel, of the host or the guest, is the only user of the image. It is therefore allowed to remember everything:
names, missing names, attributes, data, and writes it has not sent yet. Most operations of a busy system never reach
Flocon.

Flocon itself keeps a fixed amount of database pages (`--cache`). It does not map the image in memory.

## Deleted files

A file deleted while a program uses it must stay readable. The kernel tells Flocon which inodes it holds, and a file
without a name is erased when it is released, or at the next start if Flocon was killed before.
