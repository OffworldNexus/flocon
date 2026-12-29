# Changelog

## 0.3.0 (not released yet)

- **The owner's data model:** the image holds the tables `inode`, `link`, `block` and `xattr` of the model the storage
  engine had before its rewrite, with foreign keys and cascading deletes. The only difference is that the duplicate
  block index is gone.
- **No limit on the number of files:** a file's number is the row ID of its inode, 64 bits, instead of 32 bits of chunk
  ids. The reuse of freed numbers is gone: SQLite gives the number after the highest one in use.
- **Image format 4:** the table `inode` has the column `allocated`, the bytes its blocks hold. It is kept in the
  transaction of each change of the blocks, and `flocon check` reports a file where it differs from the blocks. Images
  of the previous formats, such as those of 0.2.0 or of format 3, are refused. There is no migration.
- **Faster than the owner's model:** directories keep their subdirectory counts and their listing order in memory, and a
  file's size on disk is read from its column. Against the model before this change, the storage process' CPU on the
  metadata workload fell from 14.8 s to 6.2 s, and rename, link and unlink ran 1.4 to 1.7 times faster. A cold
  `git status` on a source tree went from 0.82 s to 0.28 s. Small-file reads and deletes, and the memory of the metadata
  workload, stay slower than before the owner's model.
- **Image format 3:** images of the previous format, such as those of 0.2.0, are refused. There is no migration.
- **Logging:** messages go to standard error in a terminal, to the journal (or to syslog where there is no journal) with
  their priority under systemd and with `--daemonize`, and to the file of the global `--log-file PATH` option in any
  mode. `flocon mount --daemonize` now refuses to start when there is no journal and no syslog, unless `--log-file` is given:
  before, its messages were lost. A panic is logged as an error too. See [where messages go](docs/reference.md#where-messages-go).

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
