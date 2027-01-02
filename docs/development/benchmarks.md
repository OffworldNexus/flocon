# VM tests and benchmarks

The suite in `bench/` answers two questions:

-   **Is Flocon getting faster or slower?** `bench/run bench` runs real workloads
    in a VM, on Flocon and on other storage solutions, and `bench/run compare`
    tells a regression from noise.
-   **Can a whole OS live on Flocon?** `bench/run os-test` boots a Debian whose
    root is Flocon over virtio-fs, installs packages, loads PostgreSQL, kills the
    VM, and checks that nothing acknowledged was lost.

You need Docker with BuildKit (on Debian, the `docker-buildx` package), `uv`, and about 5 GB of disk. QEMU, virtiofsd and the rest live
in Docker images. You also want `/dev/kvm`: without it the suite still works,
but only [proves that things work](#without-kvm).

## Quick start

```bash
# Once, and after a change in bench/docker/: about 10 minutes
bench/run image

# bench/run runs under bin/heavy, which holds the machine's one lock. The binary under test is built under that same
# lock, so build and run in one bin/heavy command: FLOCON_BIN is the release binary of this worktree's build.
# FLOCON_COMMIT is only written in the results.
export FLOCON_COMMIT=$(git rev-parse HEAD)

# Does everything work?
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run bench --backends flocon,virtiofsd-auto,blk-raw --profile smoke'

# Real numbers, on a quiet machine with KVM
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run bench --backends all --profile standard --repeat 5 --out bench/results/today'

# Compare two sessions. Exit status: 0 fine, 1 worse, 2 refused.
bench/run compare bench/results/before/results.json bench/results/today/results.json

# Does a guest fsync really reach the host disk?
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run durability --backends flocon'

# Debian on Flocon, killed under load
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run os-test --backend flocon'
```

Containers run without privileges, network or access to anything but the suite,
the output and the scratch directories. Three cases need more: the `host-*`
backends and `stack` mount a file system, which takes `SYS_ADMIN` and no AppArmor
profile, and `durability` traces a process, which takes `SYS_PTRACE`.

The binary runs in a Debian trixie container: build it on trixie or older, or
link it statically.

A session writes in `--out` (by default a dated directory in `bench/results/`,
which git ignores):

| File                   | Content                                                 |
| ---------------------- | ------------------------------------------------------- |
| `results.json`         | Every run and the environment. Input of `compare`.      |
| `report.md`            | The tables                                              |
| `NNNN-*.json`          | One run, with its own environment                       |
| `logs/NNNN-*`          | Guest console, daemon output, QEMU output               |
| `suite/`               | The code that ran, so that you can edit during a session |

## Stacked images

`bench/run stack` is the baseline of composable images (issue #32): one Flocon
image per package, each mounted by the binary under test (`FLOCON_BIN`), stacked
read-only with the overlayfs of Linux, a writable layer on top, and what each
costs. Package-sized directories stacked the same way are measured beside them,
as a labelled comparison. It runs in one container with the userland image,
without a VM, and needs `CAP_SYS_ADMIN` for the mounts. [Stacked images with
overlayfs](stacked-images.md) gives the figures of a full run.

```bash
# The binary is built and run under the lock, as the other examples do.
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run stack --layers 10,100,1000,10000 --cpus 8 --memory 28g --pids-limit 200000 --out bench/results/stack'
```

It writes `stack.json` and `stack.md`. One overlay takes at most a few hundred
layers, so a bigger stack is cut into overlays of that size under one more:
overlayfs takes two levels of stacking, and the levels column says which.

Each daemon runs about eight threads, so the container's pids limit is reached
first when it is low: the host default was 2,457 on the machine measured, which
stops a stack at about 300 images. `--pids-limit` raises it for the run; set it
to at least eight times the largest count. Without it, a stack above 1,000 images
is reported as stopped by the pids limit, not measured.

A count that does not fit in memory is not forced: mounting stops when the
container's anonymous and kernel memory reach 90% of its limit, and the row says
how many images were mounted and why it stopped. A row is labelled with the
number mounted, and its levels follow from that number. Above 1,000 images, a
stop by memory or by the pids limit is accepted as a measured limit; any other
failed mount, or any shortfall at 1,000 or fewer, fails the run.

The memory is the container's own (its cgroup's `anon` and `kernel`) and the
daemons' proportional set size, not the host's slab, which other processes share.
The page cache of the image or layer files is dropped before a mount. In a Flocon
stack every daemon is new, so the first access is cold for the data and for the
names. In the directory comparison the names are warm: the dentries of the disk
file system stay cached (a container cannot drop them). Its first-time figures
come from the first repeat only, since later ones find more cached.

In the writable layer, the files to change are looked up before their copy-up,
and the two are timed apart. The copies of that layer are forced to a real copy
with `--reflink=never`; the disk is read after a sync, so a block that a copy
shares adds nothing.

## The slow disk

`bench/run slow-disk` shows what writers see when the disk is slower than the cache: the writes per second over time,
and the longest wait. It runs five scenarios, each in a VM of its own, with Flocon mounted by FUSE in the guest:

| Scenario         | What runs                                                                                      |
| ---------------- | ---------------------------------------------------------------------------------------------- |
| `steady`         | 32 writers of 4 KiB at random offsets over 128 MiB                                             |
| `light-heavy`    | 8 writers of 1 MiB beside one writer of 4 KiB that pauses 50 ms after each write               |
| `reads-creates`  | 32 random writers beside reads that bypass the cache, file creations, lookups and read-ahead   |
| `outside-reader` | 32 random writers; another program holds a read transaction on the image for a third of the run |
| `tiny-creates`   | 16 threads: 1-byte writes, file creations and attribute changes                                |

Every write of these scenarios is direct (`O_DIRECT`), so it reaches Flocon when it is made: a cached one stays in the
kernel's cache, which the mount writes back later. The kernel sends Flocon one direct write of a file at a time, so the
32 writers of one file wait in the kernel for their turn: Flocon sees a queue of one write, not of 32.

The disk is made in the guest, where the suite is root, so it needs no privilege on the host:

-   **Speed.** Flocon runs in a cgroup whose `io.max` limits what it writes to 50 MB/s (`--write-mb-s`), the writeback
    of its log and of its image included. Reads are not limited.
-   **Flushes.** The disk is a dm-delay device that holds each flush for 4 ms (`--flush-ms`). The initramfs needs
    `dm_delay` for it: run `bench/run image` once if your images are older than this command.
-   **The host's flushes are not in the figures.** QEMU ignores the guest's flushes of the host file (`cache=unsafe`).
    The file is still on the host's disk, and a busy host can slow a run.

Each VM first measures its disk from inside the cgroup, and the report gives the result beside the figures. The files
are written without the limit and the image is complete before each window (`--seconds`, 60 by default) starts.
`slow-disk.md` gives, per scenario: the operations per second (minimum, median, maximum), the latency (p50, p99,
maximum), the longest wait of a change, the longest stretch in which no change completed, the largest size of the log
file, the time the image took to be complete after the window, and the `flocon check` verdict. Then, second by second,
the changes completed and the size of the log file, which SQLite does not shrink when it starts the log over. Above it
all, the machine before and after the run, the commit (`FLOCON_COMMIT`), the digest of the binary, and the files of
`bench/` that were not committed.

Rebuilding the images also takes Debian's newest guest kernel. Figures taken in images built before this command are
from another kernel: take both sides of a comparison in the same images.

```bash
bin/heavy bash -c 'cargo build --release && FLOCON_COMMIT=$(git rev-parse HEAD) FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run slow-disk'
```

It is a model of a disk, not a disk: no seek, no cost per write request, and no slow reads. One window per scenario is
one sample: run it again before comparing two commits, and compare figures of the same machine only.

### The freeze today

The Flocon of commit `981e3fc`, 1 January 2027, one 60 s window per scenario. Intel i7-8700, 8 processors visible, host
Linux 6.12.123, guest Linux 6.12.124, KVM. Each disk measured 43.7 to 47.3 MB/s and 4.0 to 4.3 ms for a write and its
flush. The machine was very busy: load from 18 to 39, and 44 containers of other work.

| Scenario         | Longest wait of a change | Longest gap with no change | Log file at its largest | In the image after |
| ---------------- | -----------------------: | -------------------------: | ----------------------: | -----------------: |
| `steady`         |                    6.9 s |                      6.9 s |               1,652 MiB |             20.1 s |
| `light-heavy`    |                    1.0 s |                      0.6 s |               3,404 MiB |             24.0 s |
| `reads-creates`  |                   15.3 s |                     15.3 s |               2,813 MiB |              1.0 s |
| `outside-reader` |                   13.0 s |                     13.0 s |                 837 MiB |              0.2 s |
| `tiny-creates`   |                    0.4 s |                      0.3 s |                 259 MiB |              0.3 s |

-   In `steady`, no write completed for 7 s.
-   In `reads-creates` and `outside-reader`, the longest wait began before the writers were told to stop at 60 s and
    ended 6 s after. In `reads-creates`, a read waited 1.0 s.
-   In `outside-reader`, another program held its read transaction from 20 s to 40 s. Writes stopped for several
    seconds at a time, before, during and after.
-   In `light-heavy`, the light writer asks for at most 20 writes a second and got a median of 3, each after 0.2 s
    (median).
-   `tiny-creates` had no long wait in this window.

## Options

| Option                         | Default | Meaning                                              |
| ------------------------------ | ------- | ---------------------------------------------------- |
| `--cpus`, `--memory`           | 2, `3g` | Limits of the container: QEMU, daemon and page cache |
| `--guest-cpus`, `--guest-memory` | 2, 1280 | Size of the VM, memory in MiB                      |
| `--kernel generic`             | `auto`  | Boot the generic kernel for all backends             |
| `--repeat`                     | 1       | A verdict needs at least 3                           |
| `FLOCON_BENCH_HOME`            | `~/.cache/flocon/bench` | Guest image and scratch: **this is the disk you measure** |

Profiles set the amount of work: `smoke` checks that all works, `standard` is
the one to track over time, `full` exceeds the memory of the guest. They want 4,
30 and 90 GiB free.

## Backends

| Name               | What it is                                      | Guest fsync reaches the host disk                    |
| ------------------ | ----------------------------------------------- | ---------------------------------------------------- |
| `flocon`           | Flocon over virtio-fs                           | Up to Flocon: measure it                             |
| `virtiofsd-auto`   | virtiofsd, `--cache auto`                       | Yes, `fsync` on the host file                        |
| `virtiofsd-always` | virtiofsd, `--cache always --writeback`         | Yes, after the guest has written back its dirty pages |
| `9p`               | QEMU's 9p server, `cache=mmap`                  | Yes, `fsync` on the host file                        |
| `blk-raw`          | ext4 on virtio-blk, raw file, `cache=none`      | Yes, a flush becomes `fdatasync` on the image        |
| `blk-qcow2`        | Same on qcow2                                   | Yes, same                                            |
| `host-flocon`      | Flocon over FUSE, no VM                         | Up to Flocon                                         |
| `host-native`      | The host file system, no VM                     | Yes                                                  |

A backend that cheats on fsync wins every database benchmark. The table is what
the settings should do, `bench/run durability` measures it: it traces the storage
process while the guest syncs 20 times, and fails when the host syncs less. Run
it before you believe a commit rate. It counts system calls: it does not know
whether the disk honours them.

It also counts them for `syncfs`, which ends the timed writes of the other
workloads. QEMU's 9p server does nothing on `syncfs`, so timed writes on `9p` end
in the page cache of the host, and look better than they should.

Debian's cloud kernel has no 9p, so `9p` boots the generic kernel of the same
version. To compare 9p closely with the others, use `--kernel generic`.

## Workloads

| Name          | What it does                                                                         | How it checks                                          |
| ------------- | ------------------------------------------------------------------------------------ | ------------------------------------------------------ |
| `postgres`    | `initdb`, `pgbench -i`, TPC-B-like, checkpoint, `VACUUM FULL`, cold scan, read only  | TPC-B balances, history count, `pg_amcheck`, checksums |
| `packages`    | Unpacks a Debian root, `dpkg -i` in it                                               | `dpkg --verify`, `dpkg --audit`                        |
| `source-tree` | Untars a slice of Linux, `grep -r`, git, compiles Lua with `make -j4`, `rm -rf`      | SHA-256 of each file, `git status`, `git fsck`         |
| `small-files` | Creates, reads, overwrites and deletes files of 0 to 16 kB                           | SHA-256 of all contents                                |
| `sqlite`      | One transaction per row, then bulk, in WAL and rollback journal                      | Each row, `integrity_check`                            |
| `fio`         | 1M sequential, 4k random at QD1 and QD32, 4k + `fdatasync`                           | A separate crc32c job                                  |
| `big-copy`    | One large file, copied with and without `copy_file_range`                            | SHA-256 of source and copies                           |
| `appends`     | 4 KiB appended to one file, then 4 KiB with an `fdatasync` after each                | SHA-256 of both files after a cold read                |
| `metadata`    | Create, stat, list, rename, link, unlink                                             | Modes, names, link counts                              |
| `truncate`    | 4 KiB written at every 8 KiB of one file, one block each, cut in half, then deleted  | Size, SHA-256 of what is kept                          |
| `large-writes`| 1 GiB written sequentially in 1 MiB blocks, then a sync (`fio`)                      | crc32c of the file, read back after a cold read        |
| `small-writes`| 4 KiB random writes over 1 GiB at queue depth 1 and 32, and 4 KiB writes each followed by `fdatasync` (`fio`) | crc32c of the file, read back after a cold read |

**A run that fails a check has no number.** It is listed at the top of the
report, and the command exits with 1. `--sabotage` corrupts a file in
`small-files` on purpose, to see that this works.

Writes are timed up to `syncfs`. Before a `_cold` metric the guest drops its
caches and the host evicts the storage files from its page cache. Memory that a
daemon keeps for itself stays, as it would in real life. Host backends cannot
drop the kernel's dentries and inodes from a container, so their `_cold`
metadata numbers are not cold.

## Reading the results

**Memory.** Look at the peak anonymous RSS. A vhost-user daemon maps the memory
of the guest and Flocon maps its database, so VmHWM and PSS count pages that are
not the daemon's own. For 9p and virtio-blk the storage process is QEMU, whose
emulator is in the figure: compare its growth, not its level.

**CPU** is that of the storage process while the workload runs, without the
virtual CPU threads of QEMU.

**Blocks** is the number of rows of the block table of a Flocon image when the
run ends, and **final size on disk** is what the image takes on the host. A write
adds a block for the bytes it stores, cut at 1 MiB, so the count follows the write
sizes the guest kernel sends. An overwrite of bytes that blocks already hold writes
them in place and adds no block, so it does not move the count. Small writes that
add bytes cost one row each: a count that grows with the number of such writes is
that cost. A rise in the time of a write-heavy workload needs its own explanation:
the search through the index of the blocks is one candidate, and `appends` measures
it.

**Where a write goes.** Each step of `large-writes` and `small-writes` is a named
phase of the storage process. Its results have, under `storage.phases`, the seconds,
the CPU of the process, the start and end of the step on the monotonic clock
(`begin_ns`, `end_ns`), and the deltas of its counters: `wchar` and `rchar` (bytes it
asked to write and read), `write_bytes` and `read_bytes` (bytes that reached or left
the storage layer), `syscw` and `syscr`, the voluntary and involuntary context
switches (each one a wait or a hand-over between
threads), and `disk_sectors_written` (sectors the partition that holds the scratch
directory wrote, from `/proc/diskstats`, so other work on that partition counts too).
`bench/write-cost.py` prints these per 4 KiB operation, and for the large write per byte
written (its CPU and switches per GiB):

`read_bytes` is what had to come from the disk, because neither the process's cache
nor the host's page cache held it. A miss of the process's cache that the page cache
served is in `rchar` only. The queue depth steps of `small-writes` start with the
image out of the page cache, so their `read_bytes`, and part of their time, is the
warm-up. `small-writes-cached` has the host read the image back before each step.
Give the container enough memory to keep it there (`--memory 8g`), and check that
`read_bytes` of the step stays near zero.

```bash
uv run --no-project python bench/write-cost.py bench/results/NAME/results.json
```

**Which pages a flushed write writes.** `bench/flush-pages.py` mounts a new image with
the binary under test, makes 4 KiB writes each followed by `fdatasync`, and names every
page the commit writes by the table or index that owns it. It reads the frames of the
log (`<image>-wal`), whose headers give the page numbers, and maps each page with the
`dbstat` virtual table. Copy-back is the distinct pages of each log generation, which a
checkpoint writes into the image once. It needs no VM, and it runs in a scratch directory
under `/tmp/opencode`:

```bash
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon uv run --no-project python bench/flush-pages.py --scenario filled --ops 6000 --out bench/results/NAME-filled.json'
```

`--scenario filled` is the workload of `small-writes`: the 1 GiB file is filled with 1 MiB
writes and synced, then 4 KiB writes at random offsets each take an `fdatasync`.
`--scenario sparse` writes 4 KiB into a sparse file, where each write adds a block, and
`--scenario overwrite` replaces 4 KiB blocks that were already written. `--direct` sends
the exact `--size` to the daemon (buffered writes that do not extend the file reach it as
whole pages), so a size below 4 KiB needs it. The script prints, per object, the log images,
the copy-back and the pages written per operation. The copy-back of the last log generation
is written by the unmount, after the last operation: it is in the per-operation table, and
not in the bytes measured during the operations.

**Verdicts.** `compare` calls a change real when all of this is true:

1.  both sides have at least 3 good runs;
2.  the medians differ by more than 5% (`--min-change`);
3.  they differ by more than 3 standard errors, estimated from the spread;
4.  the two sets of runs do not overlap.

Otherwise the verdict is `same`, or `too noisy to tell` when only a change of
more than 15% would have been visible. A workload that used to pass and now
fails is `BROKEN`, and counts as worse. The last line gives the total: "No
regression proven" means that some metrics were too noisy, or had too few runs,
to be judged. It still exits with 0, so read it.

`compare` refuses to mix KVM and emulated results, or two profiles. It warns
when the machine, the kernel or the limits differ.

The order of the backends rotates at each repeat, so that a machine that slows
down does not always punish the same one. The report shows the load average: do
not trust a session whose load average was high.

## The full-OS test

1.  A builder VM mounts the empty file system and extracts a Debian root into it,
    then reads all of it back.
2.  The VM boots from it, with `root=flocon-test rootfstype=virtiofs rw`.
    systemd must reach `running`, with no failed unit.
3.  `apt-get install` takes PostgreSQL, git and others from a local repository.
4.  Four clients commit numbered records: three in PostgreSQL, one with the
    write, fsync, rename, fsync-the-directory idiom. Each reports a record to the
    host **after** the commit returned. pgbench loads the same database.
5.  The host kills the daemon, then QEMU, with SIGKILL.
6.  The VM boots again on what is left. Every reported record must be there and
    intact. `pg_amcheck`, `pg_checksums`, `dpkg --verify` and `debsums` must be
    clean, and the system must still install a package.
7.  It powers off, and the storage is checked offline: SQLite's
    `integrity_check` and `flocon check`, or `e2fsck`. The virtiofsd and 9p
    backends have no such check, a plain directory has nothing to verify.

SIGKILL is a crash of the processes, not a power cut: what the daemon wrote
without syncing is still in the page cache of the host, and survives. A backend
that never syncs can pass this test. `bench/run durability` covers that part.

## Without KVM

QEMU then emulates the CPU (TCG). The suite prints a banner, gives ten times more
time to everything, and marks the results `accel: tcg`. Such a session finds
bugs. Its speeds mean nothing, not even as ratios between backends.

## In CI

On each change, any runner with Docker will do:

```bash
uv run --no-project python -m unittest discover -s bench/tests
bench/run image
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run durability --backends flocon'
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run bench --backends flocon --profile smoke --out bench/results/ci'
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run os-test --backend flocon --out bench/results/ci-os'
```

Regularly, on one dedicated machine with KVM:

```bash
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run bench --backends flocon,virtiofsd-auto,virtiofsd-always,blk-raw --profile standard --repeat 5 --out bench/results/new'
bench/run compare bench/results/baseline/results.json bench/results/new/results.json
```

Keep `bench/results/*/logs` as an artifact when a job fails. Keep the baseline
from the same machine, with the same Docker images: a rebuild may bring new
versions of PostgreSQL or QEMU, and `compare` warns about it.

## Changing the suite

| Path                            | Runs in       | Content                              |
| ------------------------------- | ------------- | ------------------------------------ |
| `bench/run`, `floconbench/*.py` | The host      | Commands, sessions, reports          |
| `floconbench/inner/`            | The container | Backends, QEMU, sampling, OS test    |
| `floconbench/guest/`            | The VM        | Agent, workloads                     |
| `bench/docker/`                 | -             | The images                           |

Only `bench/docker/` needs a new `bench/run image`: the rest is mounted, or given
to the VM on a small read-only disk.

To add a workload, write a function that takes a `Context` in
`floconbench/guest/workloads/`, register it in that package's `WORKLOADS` and in
`config.py`. To add a backend, write a class in `inner/backends.py`, register it
the same way, and run `durability` on it.
