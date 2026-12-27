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

It is a normal SQLite database, with five tables:

| Table | Content |
| --- | --- |
| `inode` | One row per file: type, mode, owner, size, times, number of links. |
| `dirent` | One row per name: the directory, the name, the inode it leads to. |
| `chunk` | The data, by pieces of 64 KiB. |
| `xattr` | Extended attributes, ACLs included. |
| `meta` | The parameters of the image. |

A missing chunk is a hole. A chunk can be shorter than 64 KiB, and what is missing at its end reads as zeros, so a small
file takes little space. Chunks are numbered so that those of a file follow each other, without an index.

## Writing

All changes go through one connection. Committing each one would cost several writes to the disk, so a transaction stays
open and collects them for up to a second. A crash loses that transaction at worst.

`fsync` commits it, then flushes SQLite's write-ahead log to the disk. Several `fsync` that arrive together share one flush. When a flush fails, the disk may have lost what it was writing, so
every later `fsync` fails too, and the filesystem refuses further operations.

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
