# Changelog

## 0.3.0 (not released yet)

- **The owner's data model:** the image holds the tables `inode`, `link`, `block` and `xattr` of the model the storage
  engine had before its rewrite, with foreign keys and cascading deletes. Two things differ from that model: the
  duplicate block index is gone, and the table `inode` has the column `allocated` (see image format 5).
- **Blocks as they were written:** a write is one block of its own, covering exactly its bytes, cut only above 1 MiB, as
  in the engine before the rewrite. Overlapping blocks are trimmed or split, and `flocon check` reports blocks that overlap.
- **Images written with SQL:** a block of any length is read as it is, so an image that a builder writes with plain SQL
  reads right. The triggers of the image refuse a block that overlaps another of its file, or starts before byte 0, and
  keep `inode.allocated` the sum of the lengths of the blocks, whichever order the rows come in.
- **Overwrites in place:** a write over bytes that blocks already hold, in one run of data, changes those bytes where they
  lie. It adds, cuts and trims no block, and changes no byte count. It needs room only for the bytes it
  stores, so it is not refused on a disk that cannot cut a block. A write over zeros, or past the blocks, is stored as before.
- **Appends search no block:** a write at or past the end of the file adds its blocks without searching the block table.
  A read searches one block, the last that starts at or before the byte: no block overlaps another, so none is hidden.
- **Writes planned before they change anything:** a write that changes blocks is planned under the writer's lock, then
  applied. A truncation or a zeroing cut holds the rows it covers whole as ids only, so it keeps no block of them in memory.
  See [how a write is planned](docs/how-it-works.md#planning-a-write).
  Measured against 71c4a09 on one KVM droplet, in interleaved rounds: synced 4 KiB appends over 11 rounds had a median of
  1,198/s for 71c4a09 and 1,275/s for this change, with spreads of 661 to 1,507 and 673 to 1,557, so no slowdown is shown.
  Truncating 50,000 blocks over 5 rounds peaked at 48.5 MiB of anonymous memory for 71c4a09 and 48.2 MiB for this change
  (58.5 MiB for this change before the fix that holds covered rows as ids); the times of the cut and the delete are within
  the noise. In the five-round comparison of the other workloads, most timings were too noisy to judge, so no speed
  regression could be proven.
- **Negative allocation refused:** a file whose `allocated` is negative is damage: a write, hole or truncation of it is
  refused before it is made, even when it would make the count positive, and the store stops. Names, reads, and the
  erasure still work, so a damaged file can be removed.
- **`df -i` tells the truth:** it counts the files of the image and the numbers left for new ones, instead of 4 billion
  (`u32::MAX`). Space still limits the files: `df` shows that as before.
- **No limit on the number of files:** a file's number is the row ID of its inode, 64 bits, instead of 32 bits of chunk
  ids. The reuse of freed numbers is gone: SQLite gives the number after the highest one in use.
- **Image format 5:** an image of 0.2.0 or of format 4 is refused, and there is no migration: make the image again. The
  table `inode` has the column `allocated`, the bytes its blocks hold. The triggers of the image keep it the sum of the
  blocks, in the same transaction as each change, and `flocon check` reports a file where it differs from the blocks. A
  format 5 image made before these triggers existed has none, and is refused too.
- **Logging:** messages go to standard error in a terminal, to the journal (or to syslog where there is no journal) with
  their priority under systemd and with `--daemonize`, and to the file of the global `--log-file PATH` option in any
  mode. `flocon mount --daemonize` now refuses to start when there is no journal and no syslog, unless `--log-file` is given:
  before, its messages were lost. A panic is logged as an error too. See [where messages go](docs/reference.md#where-messages-go).
- **`flocon umount MOUNT_POINT`:** unmounts a mount of Flocon, and returns 0 only once the image is complete and no process
  holds it. `umount` and `fusermount3 -u` return before Flocon has finished writing, so they could not tell that. A failed
  stop exits with 1, says why, and names the log to keep. See [umount](docs/reference.md#umount) and [backups](docs/durability.md#backups).
- **Services:** the Debian, Ubuntu, Fedora, Rocky Linux, openSUSE and Arch Linux packages ship the template units `flocon-mount@.service` and
  `flocon-virtiofs@.service`. Each instance reads one file in `/etc/flocon/`, and `systemctl enable` starts it at boot. A
  unit that depends on another starts once it is ready, and a stop that fails leaves the unit failed, with the reason in
  the journal. See [services](docs/service.md).
- **Readiness:** `flocon mount` and `flocon virtiofs` tell systemd when they are ready, through `NOTIFY_SOCKET`, once the
  filesystem is mounted or the socket listens. They send nothing when the start fails.
- **Performance figures:** the speed picture, the [performance](docs/performance.md) page and the
  [stacked images](docs/development/stacked-images.md) page are measured again on this version, in one session on one
  machine, with the commit of each figure on its page. These are early benchmarks: take them with a grain of salt.
- **Backups made with `vacuum into` need one more command:** that copy is in rollback-journal mode, and Flocon refuses to open an
  image in that mode. `flocon check` reports such an image as a problem too. There a commit that `fsync` confirmed can be rolled
  back after a power cut: at `synchronous = normal` SQLite does not sync the directory when it removes the journal. Run
  `sqlite3 COPY 'pragma journal_mode = wal'` on the copy before mounting it, as the [backups](docs/durability.md#backups) section
  says. A copy made with the 0.2.0 instructions is image format 2, which this version does not read: run the command on it before
  mounting it with 0.2.0. Any other image in rollback mode, such as one another SQLite tool wrote, is refused the same way.
- **A failed sync of the image keeps its log:** the log gets a second name, `IMAGE-wal.failed`, beside the image, a hard link
  to the same file (a copy where there are no hard links, made under `IMAGE-wal.failed.partial` and renamed once whole). When
  that name is kept, a reader that closes last, or a start beside a reader, can no longer lose the commits that the failed
  sync left only in the log. The image is refused while either name exists, `flocon umount` does not report it complete while
  the kept name or the partial copy exists, and it is recovered from a copy as
  [after a failed flush](docs/durability.md#after-a-failed-flush) says. A stop that only waits for a reader, and a copy that
  fails for space, keep nothing new.
- **A failed flush of the log keeps its log, and a start after it is refused:** after a failed flush of the log, the log gets
  the same second name, `IMAGE-wal.failed`, and the next start refuses the image and says how to recover. A start appends
  after the pages that the failed flush could not write, and its sync would succeed without writing them again, so the start
  is refused as a failed sync of the image is. The first sync of a start that fails is kept the same way. Where no second
  name can be made, nothing refuses the start: the `-wal` beside the image is then the only copy, and
  [what a start still opens](docs/durability.md#what-a-start-still-opens) lists that case and the others.
- **A failure that keeps no synced second name keeps the log beside the image:** a failed sync of the directory after the
  name was made, or a failed sync of the image whose name cannot be kept, and every failed flush of the log or sync that
  SQLite reports, leave the `-wal` beside the image: no connection of Flocon deletes it or folds it into the image when the
  store closes, and the kept name, once made, is never removed by Flocon. A program
  that reads the image and closes last can still delete it. Without a kept name or a partial copy, nothing refuses the image
  in a start: recover from a copy of the image and its log as a pair, and do not start on the original: see
  [after a failed flush](docs/durability.md#after-a-failed-flush).

## 0.2.0 (2026-12-28)

The first packaged version, rewritten from the prototype.

- **A complete Linux filesystem in one file:** owners, permissions, links, extended attributes, sparse files. It passes
  the 8789 checks of pjdfstest.
- **Two ways to use it:** `flocon mount` through FUSE, and `flocon virtiofs` for virtual machines, which can boot from
  an image.
- **Safe after a crash:** what `fsync` acknowledged stays, and the image is consistent without a repair.
- **Packages** for Debian, Ubuntu, Fedora, Rocky Linux, openSUSE, Alpine and Arch Linux, and a static binary.
- **Licence:** Apache 2.0, instead of WTFPL.
- **Virtual machines:** `flocon virtiofs` offers 63 request queues, and QEMU sets how many the machine uses, with
  `num-request-queues`.
- **Many machines:** `flocon virtiofs` no longer runs out of file descriptors after about a dozen machines have come and
  gone. A machine that leaves while `flocon virtiofs` stops no longer makes it exit with an error.
- **Sockets:** `flocon virtiofs` replaces only an unused socket left by an earlier run. It refuses a path that holds
  a file, a link or the image, and a socket that another process listens on. Of two `flocon virtiofs` on one socket,
  one serves and the other refuses. A server removes only its own socket when it stops; a `<socket>.lock` file stays
  beside it.
- **Full disk:** when the host's disk is nearly full, Flocon keeps 64 MiB of it free and refuses new data with "no space
  left on device", though deleting files still works. A write can succeed and fail only later, at `fsync` or `close`,
  so only a successful `fsync` guarantees the data.
- **Failed flushes:** when Flocon cannot flush its log to the host's disk, it stops, and every later request fails until
  it is started again. Data written since the last successful `fsync` may be lost: write it again.
- **Stopping:** if Flocon cannot write everything into the image as it stops, it fails and keeps the `-wal` file beside
  the image, instead of reporting success.
- **Symbolic links:** `fsync` on an image reached through a symbolic link syncs the log file that SQLite really writes,
  which sits beside the file the link leads to. So what `fsync` acknowledged survives a power cut.
- **Hard links:** an image with more than one hard link is refused: each name would keep its own `-wal` file, and a
  crash could lose changes. The troubleshooting guide says how to recover it.
- **Opening an image:** errors name the file and say why. "not a Flocon image" is for any file that is not one, such as
  an empty file, another SQLite database or a damaged image. A failed open leaves the image free for the next command.
- **Write-protected log:** `mount` and `virtiofs` refuse to start while the `-wal` or `-shm` beside the image is
  write-protected, and name that file.
- **Checking is read-only:** `flocon check` never changes the image or its `-wal` file, so diagnosing a damaged image
  cannot damage it further.
- **Long-lived images:** the numbers of erased files are reused, so an image does not run out of file numbers after
  about 4 billion creations.
- **Mounting from packages:** every package depends on `fuse3`, which brings `fusermount3`, the program that
  `flocon mount` needs. Without it, the mount error names the package to install.
- **Licence notices:** the packages include the licence notices of the libraries that the binaries contain.
- **Documentation:** an install page, a tutorial that boots a virtual machine from an image, a reference of the
  commands, a troubleshooting guide, and a page on performance with its weak points.

**Known limits:** heavy random writes in large files are slow. On a slow disk, they can block other writes for several
seconds (#5). Images made by the prototype cannot be opened. An image holds at most 16 TiB of data, even if a sparse
file can look larger. The image format may change again before 1.0.
