# A whole filesystem in one SQLite file

![A snow bunting, Flocon's mascot](brand/mascot.svg){ width=260 align=right }

Flocon ("snowflake" in French) stores a complete Linux filesystem in a single SQLite database. Mount it on your machine
through FUSE, or give it to a virtual machine through virtio-fs.

![Speed compared with regular virtiofs, in a virtual machine. Installing Debian packages: 2× faster. Compiling code: Same speed. Unpacking a Debian system: 1.5× faster. Writing large files: Same speed. Small random writes in big files: 2× slower. Deleting many files: 1.6× slower. Early benchmarks: take with a grain of salt.](brand/speed-light.svg#only-light)
![Speed compared with regular virtiofs, in a virtual machine. Installing Debian packages: 2× faster. Compiling code: Same speed. Unpacking a Debian system: 1.5× faster. Writing large files: Same speed. Small random writes in big files: 2× slower. Deleting many files: 1.6× slower. Early benchmarks: take with a grain of salt.](brand/speed-dark.svg#only-dark)

Early benchmarks: take them with a grain of salt. [Performance](performance.md) has the numbers and the reasons.

<div class="grid cards" markdown>

- **[Install](install.md)**

    Packages for the main distributions.

- **[Getting started](getting-started.md)**

    Create an image, mount it.

- **[Tutorial](tutorial.md)**

    Install Debian into one file, and boot it.

- **[Virtual machines](virtual-machines.md)**

    Share an image with QEMU, or boot from it.

- **[Reference](reference.md)**

    Every command and option.

- **[Troubleshooting](troubleshooting.md)**

    Error messages, and what to do about them.

- **[Durability](durability.md)**

    What survives a crash, and how to back up.

- **[How it works](how-it-works.md)**

    The schema, the transactions, the caches.

- **[Performance](performance.md)**

    Measured speeds, and where Flocon is slow.

</div>

## Why

A directory full of files is slow to copy, awkward to snapshot and hard to move between machines. A disk image is one
file, but its size is fixed and only a kernel can read it.

A Flocon image is one file too. It grows and shrinks with its content, is always consistent, and any SQLite client can
look inside:

```console
$ sqlite3 disk.flocon "select cast(name as text), size from link join inode on inode.id = child_id limit 3"
etc|0
hostname|7
usr|0
```

Look, but don't write: Flocon relies on rules that SQLite does not know about.

## Limits

- Linux only.
- One Flocon process per image, so one host or one virtual machine at a time.
- An image can hold 16 TiB of data. A sparse file can appear larger, up to 128 TiB.
- Flocon sets no limit on the number of files: a file's number is the row ID of its inode, 64 bits.
- Images of format 4 or earlier, such as those of Flocon 0.2.0, are refused, and this version does not upgrade them. The
  command `flocon upgrade` brings an image of format 5 or later to the current format; no change of format exists yet.
- Access times are those of the last explicit change, as with `noatime`.
- `fallocate` extends a file but does not reserve space.
- The format may change before 1.0. A version refuses the images it cannot read.
