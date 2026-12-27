# Performance

How fast Flocon is, and where it is slow, measured on one machine with the suite of the repository
([VM tests and benchmarks](development/benchmarks.md)).

!!! warning "One busy machine, very few runs"

    The machine did other work during the measurements: its load average, at the start of a run, went from 3 to 19, on 8
    CPUs. Each workload ran once, and PostgreSQL twice. Between those two runs, the same figure for the same setup
    changed by up to ten times. These numbers give orders of magnitude: read something into large gaps only.

## What was measured

| | |
| --- | --- |
| Date | 27 December 2026 |
| Flocon | 0.2.0, release build of commit `14cc57b` (the program code of `6c4f09b` on `develop`) |
| Processor | Intel Core i7-8700, 8 CPUs for the machine that ran the tests (a container) |
| Memory and disk | 32 GiB, XFS on a SATA SSD |
| Host kernel | Linux 6.12.122 (Debian) |
| Limits | 2 CPUs and 3 GiB for QEMU, the storage daemon and its page cache |
| Virtual machine | KVM, 2 CPUs, 1280 MiB |

In a virtual machine, Flocon is compared with the two usual ways to give it a filesystem:

- **virtiofsd**: a directory of the host, shared through virtio-fs (`--cache auto`). Its files are ordinary files of the
  host, not one file.
- **raw image**: an ext4 filesystem in a raw disk image, on virtio-blk. One file, of a fixed size.

In all three, each `fsync`, `fdatasync` and `syncfs` of the guest made the host sync at least once, so that the speeds
of durable writes compare like with like.

Where a line says "empty caches", the caches of the kernels were emptied first: the guest's, and the host's cache of
file contents. The database pages that the Flocon process keeps in its own memory (`--cache`) were not, so Flocon may do
better in those lines than on a true first read.

## The weak points

- **Small random writes and reads in large files** are Flocon's weakest point. One at a time, 4 KiB writes are 9 to 17
  times slower than on the other two, and reads 8 to 10 times. With 32 requests at once, the raw image reads 20 times
  faster. The slowest 1 % of these requests take more than 11 ms (writes) and 20 ms (reads), where the others stay under
  1 ms.
- **Writing large files** is about 3 times slower than on the others in 1 MiB blocks, and copying a large file 3 to 4
  times slower.
- **Databases that sync often.** One sync of PostgreSQL's log took 3 to 8 ms on Flocon, and under 1 ms on the other
  two. Making it cheaper is [planned](https://forge.offworld.nexus/OffworldNexus/flocon/issues/6). PostgreSQL also did
  fewer transactions than on the raw image in both runs, but Flocon had the busier machine both times: no factor is
  given.
- **Creating files, and unpacking a part of Linux,** took 3 to 5 times longer than on a raw image.
- **Deleting and renaming many files** is slower than on a raw image by 4 to 13 times.
- **Reading a SQLite database written with a rollback journal,** with empty caches, took about 10 times longer than on
  the other two. With the WAL journal, it took the same time.
- **Memory.** The Flocon process used up to 86 MiB of its own, `virtiofsd` up to 10 MiB.

Two more are known, and were not measured here:

- On a slow disk, after a burst of random writes, the next writes can wait for
  [several seconds](https://forge.offworld.nexus/OffworldNexus/flocon/issues/5).
- Deleting a large file [can hold up other writers](https://forge.offworld.nexus/OffworldNexus/flocon/issues/35).

## In a virtual machine

Better values are higher for speeds, and lower for times.

### Large files

| 1 GiB file | Flocon | virtiofsd | raw image |
| --- | ---: | ---: | ---: |
| Write with `fio` in 1 MiB blocks, then sync (MiB/s) | 48 | 137 | 136 |
| Read in 1 MiB blocks (MiB/s) | 68 | 171 | 109 |
| Write from a program, then `syncfs` (MiB/s) | 50 | 76 | 129 |
| Copy with `cp --reflink=never` (MiB/s) | 18 | 54 | 68 |
| Read again with `dd`, empty caches (MiB/s) | 236 | 233 | 138 |
| Random 4 KiB reads, one at a time (per second) | 508 | 4,890 | 4,200 |
| Random 4 KiB reads, 32 at a time (per second) | 2,380 | 2,540 | 48,900 |
| Random 4 KiB writes, one at a time (per second) | 854 | 14,600 | 7,980 |
| Random 4 KiB writes, 32 at a time (per second) | 1,920 | 17,800 | 28,600 |
| Random 4 KiB write then `fdatasync` (per second) | 281 | 295 | 800 |

The random reads and writes, except the last line, bypass the cache of the guest and are not followed by a sync.

### Databases

PostgreSQL, two runs, written as first / second:

| | Flocon | virtiofsd | raw image |
| --- | ---: | ---: | ---: |
| Load average at the start of the run | 11 / 9 | 4 / 19 | 4 / 3 |
| One sync of its log (ms) | 3.3 / 8.2 | 0.87 / 0.67 | 0.85 / 0.78 |
| TPC-B, 8 clients (transactions per second) | 409 / 353 | 995 / 320 | 981 / 1,200 |
| Fill the database, `pgbench -i` (s) | 32 / 29 | 12 / 48 | 10 / 12 |
| `VACUUM FULL` (s) | 58 / 32 | 24 / 54 | 17 / 39 |
| Read only, 8 clients (transactions per second) | 29,300 / 27,100 | 29,900 / 22,900 | 29,200 / 20,900 |
| Read the whole table after a restart, empty caches (s) | 1.3 / 13.4 | 1.1 / 4.0 | 1.1 / 2.1 |

SQLite, one run:

| | Flocon | virtiofsd | raw image |
| --- | ---: | ---: | ---: |
| One commit per row, WAL (per second) | 400 | 660 | 335 |
| One commit per row, rollback journal (per second) | 58 | 93 | 76 |
| 200,000 rows in one transaction, WAL (rows per second) | 219,000 | 76,000 | 336,000 |
| Read all rows, empty caches, after the rollback journal (s) | 1.6 | 0.15 | 0.17 |

### Many files

| | Flocon | virtiofsd | raw image |
| --- | ---: | ---: | ---: |
| Unpack a Debian system (s) | 5.8 | 8.9 | 2.7 |
| Install 60 packages with `dpkg` (s) | 30 | 54 | 32 |
| Verify them, empty caches (s) | 11 | 6.4 | 17 |
| Unpack a part of Linux, 10,000 files (s) | 4.9 | 6.3 | 1.1 |
| Search it with `grep`, empty caches (s) | 5.3 | 3.2 | 7.8 |
| `git add` and `git commit` of it (s) | 11.4 | 10.8 | 3.8 |
| Compile Lua (s) | 2.3 | 2.3 | 2.2 |
| Delete it with `rm -rf` (s) | 4.1 | 2.4 | 0.45 |
| Create small files (per second) | 1,990 | 1,580 | 7,100 |
| Read them, empty caches (per second) | 2,290 | 1,810 | 3,470 |
| Overwrite them (per second) | 2,490 | 1,870 | 6,330 |
| Delete them (per second) | 3,170 | 6,570 | 40,600 |
| Create empty files (per second) | 7,150 | 4,270 | 35,500 |
| `stat`, empty caches (per second) | 23,500 | 33,600 | 132,000 |
| Rename (per second) | 4,400 | 5,280 | 19,100 |

## Mounted on the host

`flocon mount`, compared with the host's own filesystem, XFS, which is not one file. Figures that need empty caches of
names and attributes are left out: the suite cannot empty them outside a virtual machine.

| | Flocon | host filesystem |
| --- | ---: | ---: |
| Write 1 GiB in 1 MiB blocks, then sync (MiB/s) | 81 | 147 |
| Read it in 1 MiB blocks (MiB/s) | 46 | 183 |
| Random 4 KiB reads, one at a time (per second) | 18,700 | 5,060 |
| Random 4 KiB writes, one at a time (per second) | 703 | 11,300 |
| Random 4 KiB writes, 32 at a time (per second) | 1,120 | 27,100 |
| Random 4 KiB write then `fdatasync` (per second) | 470 | 1,020 |
| Create small files (per second) | 5,940 | 9,920 |
| Delete them (per second) | 10,900 | 27,100 |
| Rename (per second) | 13,700 | 74,300 |
| Unpack a part of Linux (s) | 1.8 | 1.0 |
| Search it with `grep`, empty caches (s) | 1.1 | 6.8 |
| `git add` and `git commit` of it (s) | 6.6 | 3.6 |
| Compile Lua (s) | 2.3 | 2.6 |
| Delete it with `rm -rf` (s) | 1.9 | 0.74 |

The random reads and the `grep` come out ahead most likely because Flocon serves them from its own cache, which is not
emptied; the run does not show how much.

## Measure it yourself

These commands repeat each workload three times, more than was done here. You need Docker, `uv`, `/dev/kvm` and about
30 GB of free disk. The last one runs only the four workloads measured on the host. From the root of the repository:

```bash
bench/run image
cargo build --release
export FLOCON_BIN=$PWD/target/release/flocon
bench/run durability --backends flocon,virtiofsd-auto,blk-raw
bench/run bench --backends flocon,virtiofsd-auto,blk-raw --profile standard --repeat 3
bench/run bench --backends host-flocon,host-native --workloads fio,small-files,metadata,source-tree --profile standard --repeat 3
```

[VM tests and benchmarks](development/benchmarks.md) explains the workloads, and how to compare two sessions.
