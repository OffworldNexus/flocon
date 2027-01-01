# Performance

How fast Flocon is, and where it is slow, measured on one machine with the suite of the repository
([VM tests and benchmarks](development/benchmarks.md)).

These are early benchmarks: take them with a grain of salt.

## Against regular virtiofs

This is the source of the speed picture on the [home page](index.md) and in the README. It compares Flocon with
virtiofsd (`--cache auto`): a folder of the host shared with the virtual machine, which Flocon would replace. Both ran in
one session, on one machine, and their runs alternate. Each backend ran five times. The median is shown, and the range is
the lowest and the highest of the five runs. The verdict follows the medians: **same speed** when they are within 1.2 times
of each other, otherwise the median ratio. The ratio has one decimal below 2 times, and is a whole number from 2 times up.

| Row | Measured | Flocon: median (runs) | virtiofsd: median (runs) | Verdict |
| --- | --- | ---: | ---: | --- |
| Installing Debian packages | `dpkg -i` of 60 packages (s) | 23.6 (23.1–23.9) | 52.4 (51.8–52.8) | 2× faster |
| Compiling code | Compile Lua with `make -j4` (s) | 2.57 (2.52–2.62) | 2.72 (2.66–2.75) | same speed |
| Unpacking a Debian system | Unpack a Debian root (s) | 9.09 (8.86–10.1) | 13.9 (13.6–14.4) | 1.5× faster |
| Writing large files | `fio`, 1 MiB blocks, then sync (MiB/s) | 139 (133–143) | 147 (108–150) | same speed |
| Small random writes in big files | `fio`, 4 KiB, one at a time (per second) | 3,640 (3,400–3,730) | 7,430 (7,370–7,530) | 2× slower |
| Deleting many files | Delete small files (per second) | 2,550 (2,300–2,660) | 4,040 (3,990–4,110) | 1.6× slower |

The bars of the picture show these medians. The runs varied: large writes ranged from 133 to
143 MiB/s on Flocon and from 108 to 150 MiB/s on virtiofsd, so that row is within the noise.
The largest losses are the small random writes, 2 times slower, and the deletes, 1.6 times slower. The largest gain is
installing packages, 2 times faster. Read the ratios as rough, and the ranges as the measure of their noise.

| | This session |
| --- | --- |
| Session | 1 January 2027 |
| Code | Flocon 0.2.0, release build of commit `355c6b1` (the head of `develop` when it was measured); virtiofsd 1.13.2 |
| Machine | Intel Xeon Platinum 8168, 2.70 GHz, 8 CPUs, 16 GiB; a virtual machine with KVM, Debian 13 |
| Virtual machine | KVM, 2 CPUs, 1280 MiB; QEMU, the daemon and the page cache: 2 CPUs and 3 GiB |
| Runs | 5 per backend and workload; all 40 runs passed their data checks |
| Command | `bench/run bench --backends flocon,virtiofsd-auto --profile standard --repeat 5` |

## Flocon on its own

All the measurements of Flocon in a virtual machine, from the session of 1 January 2027: five runs of every workload.
Each row gives the median, then the lowest and the highest run. For speeds, higher is better; for times, lower is
better. "Empty caches" means the kernels' caches were emptied just before the step: the guest's, and the host's cache of the image file. The pages Flocon keeps in its own memory (`--cache`) were not, so Flocon may do better there than on a true first read. "Warm" means nothing was emptied.

### PostgreSQL

PostgreSQL 17, scale 20, 8 clients, one minute per TPC-B-like run.

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Create the database cluster (`initdb`) | s | 2.09 | 1.98–2.38 |
| One sync of the write-ahead log | µs | 2,760 | 1,040–3,350 |
| Fill the database (`pgbench -i`) | s | 10.3 | 9.85–11.6 |
| TPC-B-like transactions | tps | 1,570 | 1,560–1,590 |
| TPC-B-like latency | ms | 5.08 | 5.03–5.13 |
| Checkpoint | s | 1.07 | 1.01–1.39 |
| `VACUUM FULL` | s | 9.98 | 9.74–10.9 |
| Restart the server, empty caches | s | 0.141 | 0.140–1.31 |
| Scan the whole table after a restart, empty caches | s | 0.971 | 0.921–1.00 |
| Read only, 8 clients | tps | 25,200 | 24,700–26,000 |

### Debian packages

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Unpack a Debian root | s | 9.09 | 8.86–10.1 |
| Install 60 packages with `dpkg -i` | s | 23.6 | 23.1–23.9 |
| Verify them with `dpkg --verify`, empty caches | s | 5.45 | 5.34–5.48 |

### A slice of the Linux source tree

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Unpack it (`tar`) | s | 8.99 | 8.85–9.31 |
| Search it with `grep -r`, empty caches | s | 1.99 | 1.88–2.02 |
| Search it with `grep -r`, warm | s | 0.866 | 0.854–0.879 |
| `git add` and `git commit` of it | s | 14.2 | 14.1–15.0 |
| `git status`, empty caches | s | 0.428 | 0.402–0.433 |
| `git status`, warm | s | 0.0380 | 0.0374–0.0387 |
| Compile Lua with `make -j4` | s | 2.57 | 2.52–2.62 |
| Delete it with `rm -rf` | s | 8.42 | 8.22–8.74 |

### Small files

Files of 0 to 16 kB.

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Create | files/s | 1,640 | 1,490–1,670 |
| Read, empty caches | files/s | 3,680 | 3,070–3,780 |
| Read, warm | files/s | 6,390 | 5,070–6,750 |
| Overwrite | files/s | 2,340 | 2,030–2,390 |
| Delete | files/s | 2,550 | 2,300–2,660 |

### SQLite

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| One commit per row, WAL | commits/s | 477 | 474–488 |
| One commit per row, rollback journal | commits/s | 168 | 151–169 |
| Bulk insert in one transaction, WAL | rows/s | 219,000 | 119,000–222,000 |
| Bulk delete | rows/s | 352,000 | 211,000–545,000 |
| Read all rows, empty caches, WAL | s | 0.445 | 0.171–0.481 |
| Read all rows, empty caches, rollback journal | s | 0.195 | 0.181–0.286 |

### `fio`

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Sequential write, 1 MiB blocks, then sync | MiB/s | 139 | 133–143 |
| Sequential read, 1 MiB blocks | MiB/s | 271 | 262–276 |
| Random read, 4 KiB, one at a time | IOPS | 4,930 | 4,640–5,120 |
| Random read, 4 KiB, one at a time, 99th percentile | µs | 700 | 684–725 |
| Random read, 4 KiB, 32 at a time | IOPS | 26,200 | 25,800–26,300 |
| Random write, 4 KiB, one at a time | IOPS | 3,640 | 3,400–3,730 |
| Random write, 4 KiB, one at a time, 99th percentile | µs | 750 | 741–774 |
| Random write, 4 KiB, 32 at a time | IOPS | 6,250 | 6,180–6,510 |
| Random 4 KiB write, then `fdatasync` | IOPS | 918 | 899–939 |

### Large files

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Write, then sync | MiB/s | 150 | 146–151 |
| Copy with `copy_file_range` | MiB/s | 117 | 110–128 |
| Copy with plain reads and writes | MiB/s | 96.2 | 92.1–109 |
| Read, empty caches | MiB/s | 305 | 268–313 |

### Appends

Small appends to one file.

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Append 4 KiB | appends/s | 31,200 | 30,400–32,600 |
| Append bandwidth | MiB/s | 122 | 119–127 |
| Append 4 KiB, then `fdatasync` | appends/s | 832 | 808–837 |

### Truncation

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Fill a large file | s | 6.09 | 5.76–6.34 |
| Truncate it to half its size | s | 0.580 | 0.570–0.600 |
| Delete it | s | 0.579 | 0.375–0.609 |

### Metadata

| Measure | Unit | Median | Lowest–highest |
| --- | --- | ---: | ---: |
| Create empty files | ops/s | 3,680 | 3,550–3,870 |
| `stat`, empty caches | ops/s | 13,000 | 12,500–14,400 |
| `stat`, warm | ops/s | 346,000 | 339,000–349,000 |
| List a directory, empty caches | ops/s | 215,000 | 177,000–236,000 |
| Rename | ops/s | 2,620 | 2,530–2,690 |
| Hard link | ops/s | 3,850 | 3,770–3,880 |
| Unlink, in pairs | ops/s | 1,850 | 1,790–1,910 |

## Memory and CPU

The memory of the Flocon process that serves the workload, and the CPU it used, in the same session. The figures are the
median of five runs. The anonymous memory is the process's own; the figures do not include the virtual machine's memory.

| Workload | Peak anonymous memory (MiB) | CPU of the Flocon process (s) |
| --- | ---: | ---: |
| PostgreSQL | 89.9 | 31.4 |
| Debian packages | 40.8 | 9.48 |
| Linux source tree | 67.4 | 12.1 |
| Small files | 61.4 | 10.8 |
| SQLite | 64.9 | 5.06 |
| `fio` | 61.3 | 107 |
| Large files | 53.0 | 19.1 |
| Appends | 44.1 | 8.60 |
| Metadata | 10.3 | 8.53 |
| Truncation | 45.7 | 6.82 |

## Durability and a whole system

[Durability](durability.md) covers what a crash may and may not lose. The suite checks it in two ways. Both checks ran on commit `355c6b1`.

`bench/run durability` counts the host syncs that one guest `fsync` causes. For Flocon it is 1.00: a guest sync reaches
the host disk once, and the suite counts that as durable.

`bench/run os-test` installs a whole Debian on Flocon, loads PostgreSQL, kills the daemon and the virtual machine under
load, and boots again. All 17 steps passed. 19,115 commits were acknowledged before the kill, and all of them were there
afterwards.

## Mounted on the host

`flocon mount` on the host (FUSE, no virtual machine), compared with the host's own file system, which is ext4 here and not
one file. Both ran in this session, five runs per workload. Each cell gives the median, then the lowest and the highest run.

| Measure | Unit | Flocon | Host file system |
| --- | --- | ---: | ---: |
| Sequential write, 1 MiB blocks, then sync | MiB/s | 265 (256–368) | 659 (477–729) |
| Sequential read, 1 MiB blocks | MiB/s | 320 (313–324) | 1,120 (886–1,150) |
| Random read, 4 KiB, one at a time | IOPS | 12,200 (11,800–12,700) | 6,530 (6,500–6,570) |
| Random write, 4 KiB, one at a time | IOPS | 8,110 (7,140–8,960) | 19,100 (18,500–19,200) |
| Random write, 4 KiB, 32 at a time | IOPS | 7,490 (7,280–7,620) | 67,900 (67,200–70,000) |
| Random 4 KiB write, then `fdatasync` | IOPS | 1,050 (1,040–1,060) | 1,870 (1,830–1,880) |
| Create small files | files/s | 4,090 (3,870–4,350) | 12,400 (12,100–12,500) |
| Delete small files | files/s | 7,300 (6,300–7,620) | 49,600 (46,000–50,100) |
| Rename | ops/s | 9,310 (9,090–9,380) | 40,100 (39,900–40,200) |
| Write a large file | MiB/s | 733 (553–854) | 362 (352–1,120) |
| Unpack a part of Linux | s | 3.09 (3.02–3.32) | 0.713 (0.693–0.730) |
| Search it with `grep`, empty caches | s | 0.980 (0.953–1.01) | 1.31 (1.30–1.35) |
| `git add` and `git commit` of it | s | 7.92 (7.67–8.12) | 3.77 (3.74–3.81) |
| Compile Lua with `make -j4` | s | 2.64 (2.59–2.76) | 2.59 (2.58–2.72) |
| Delete it with `rm -rf` | s | 3.48 (3.19–4.07) | 0.395 (0.392–0.402) |
| Unpack a Debian root | s | 3.14 (2.89–3.29) | 0.946 (0.906–1.08) |
| Install 60 packages with `dpkg -i` | s | 14.6 (14.4–14.7) | 9.96 (9.80–10.3) |

The host runs cannot empty the caches of names and attributes, so cold metadata figures are left out. On the host, Flocon
is a FUSE process of its own, and the host file system is part of the kernel: the table compares them as they ran, and
is not a tuning guide. Flocon's own `--cache` pages are not emptied here either, so the cold `grep` and the single random
reads are not cold-disk wins.

## Stacked images

Stacks of Flocon images, one image per package, mounted together with overlayfs, are measured on
[their own page](development/stacked-images.md).

## Where it is slow

- **Many small files and metadata.** Deleting small files runs at about 2,550 a second, 1.6 times
  slower than on virtiofs. `rm -rf` of the Linux source slice took 8.42 s, against 5.18 s on
  virtiofs. Links run at about 3,850 a second, unlinks at about 1,850 and
  renames at about 2,620.
- **Sequential reads.** Reads in 1 MiB blocks ran at 271 MiB/s, against 427 MiB/s on virtiofs.
- **Small random writes in big files.** One at a time, 4 KiB writes ran at about 3,640 a
  second, 2 times slower than on virtiofs. Writes of 32 at a time ran at about 6,250 a second.
- **Databases that sync often.** One sync of the PostgreSQL log took 2,760 µs. SQLite
  with the rollback journal made about 168 commits a second, against about
  477 with the WAL journal.
- **Memory.** The process's own memory peaked between 10.3 MiB (metadata) and 89.9 MiB (PostgreSQL); the table above has each one.

Two more are known, and were not measured here:

- On a slow disk, after a burst of random writes, the next writes can wait for
  [several seconds](https://forge.offworld.nexus/OffworldNexus/flocon/issues/5).
- Deleting a large file [can hold up other writers](https://forge.offworld.nexus/OffworldNexus/flocon/issues/35).

## Measure it yourself

These commands repeat each workload five times, as the figures above did. You need Docker, `uv`, `/dev/kvm` and about 30
GB of free disk. The stack needs a container of 12 GiB, so a machine with 16 GiB or more. From the root of the
repository:

```bash
bench/run image
cargo build --release
export FLOCON_BIN=$PWD/target/release/flocon
bench/run bench --backends flocon,virtiofsd-auto --workloads packages,source-tree,fio,small-files --profile standard --repeat 5
bench/run bench --backends flocon --workloads postgres,sqlite,appends,metadata,big-copy,truncate --profile standard --repeat 5
bench/run bench --backends host-flocon,host-native --workloads packages,source-tree,fio,small-files,metadata,big-copy --profile standard --repeat 5
bench/run durability --backends flocon
bench/run os-test --backend flocon
bench/run stack --layers 10,100,500,1000 --cpus 8 --memory 12g --pids-limit 100000
bench/run stack --layers 10000 --repeat 1 --cpus 8 --memory 12g --pids-limit 100000
```

The first two `bench/run bench` commands give the figures of [Flocon on its own](#flocon-on-its-own) and the virtiofs
table; the third gives the host table.

[VM tests and benchmarks](development/benchmarks.md) explains the workloads, and how to compare two sessions.
