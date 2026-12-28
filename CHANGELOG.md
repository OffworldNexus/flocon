# Changelog

## 0.2.0 (not released yet)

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
- **Full disk:** when the host's disk is full, a write fails with `ENOSPC` ("no space left on device"), instead of an
  I/O error. Flocon never accepts more writes than the disk can hold.
- **Failed writes stay failed:** after a sync fails, every later sync fails too, and closing the image reports it.
  Flocon does not acknowledge data that may be lost.
- **Stopping:** if Flocon cannot write everything into the image as it stops, it fails and keeps the `-wal` file beside
  the image, instead of reporting success.
- **Symbolic links:** an image reached through a symbolic link is synced through the log that SQLite writes, so what
  `fsync` acknowledged survives a power cut.
- **Hard links:** an image with more than one hard link is refused: each name would keep its own `-wal` file, and a
  crash could lose changes. The troubleshooting guide says how to recover it.
- **Opening an image:** errors name the file and say why. "not a Flocon image" is only for a file that SQLite cannot
  read as a database. A failed open leaves the image free for the next command.
- **Write-protected log:** `mount` and `virtiofs` refuse to start while the `-wal` or `-shm` beside the image is
  write-protected, and name that file.
- **Checking is read-only:** `flocon check` never changes the image or its `-wal` file, so diagnosing a damaged image
  cannot damage it further.
- **Long-lived images:** once the highest file number is in use, the lowest free one is taken, so an image no longer
  refuses new files after about 4 billion creations.
- **Mounting from packages:** the `deb` and `rpm` packages bring `fusermount3`, which `flocon mount` needs. If it is
  missing, the error names the package to install.
- **Licence notices:** the packages include the licence notices of the libraries that the binaries contain.
- **Documentation:** an install page, a tutorial that boots a virtual machine from an image, a reference of the
  commands, a troubleshooting guide, and a page on performance with its weak points.

**Known limits:** heavy random writes in large files are slow. On a slow disk, they can block other writes for several
seconds (#5). Images made by the prototype cannot be opened. An image holds at most 16 TiB of data, even if a sparse
file can look larger. The image format may change again before 1.0.
