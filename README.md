<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/brand/header-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset=".github/brand/header-light.svg">
  <img src=".github/brand/header-light.svg" alt="flocon: One flake. A whole filesystem." width="960">
</picture>

<p align="center">
  <a href="https://offworldnexus.github.io/flocon/">Documentation</a> ·
  <a href="https://offworldnexus.github.io/flocon/virtual-machines/">Virtual machines</a> ·
  <a href="https://offworldnexus.github.io/flocon/how-it-works/">How it works</a> ·
  <a href="https://forge.offworld.nexus/OffworldNexus/flocon/issues">Issues</a>
</p>

# A whole filesystem in one SQLite file

Flocon ("snowflake" in French) stores a complete Linux filesystem in a single SQLite database. Mount it on
your machine, or give it to a virtual machine as its root.

- **One file.** Unmount it with `flocon umount`, which waits until the image is complete, then copy the image: you have a backup.
- **Really a filesystem.** Permissions, ACLs, hard links, extended attributes, sparse files, `O_TMPFILE`,
  atomic renames.
- **Crash-safe.** An operation is applied entirely or not at all, and `fsync` means it.
- **Two ways in.** FUSE for the host, virtio-fs for QEMU and other hypervisors.
- **Modest.** Memory is bounded by a setting, not by the size of your files.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset=".github/brand/speed-dark.svg">
  <source media="(prefers-color-scheme: light)" srcset=".github/brand/speed-light.svg">
  <img src=".github/brand/speed-light.svg" alt="Speed compared with regular virtiofs, in a virtual machine. Installing Debian packages: 2× faster. Compiling code: Same speed. Unpacking a Debian system: 1.5× faster. Writing large files: Same speed. Small random writes in big files: 2× slower. Deleting many files: 1.6× slower. Early benchmarks: take with a grain of salt." width="960">
</picture>

These are early benchmarks: take them with a grain of salt. The [performance page](https://offworldnexus.github.io/flocon/performance/)
has the numbers and the reasons.

## Getting started

Flocon runs on Linux. [Install it](https://offworldnexus.github.io/flocon/install/) from a package or from source.

Create an image and mount it:

```bash
flocon mkfs disk.flocon --uid $(id -u) --gid $(id -g)
mkdir -p mnt
flocon mount disk.flocon mnt
```

It stays in the foreground: Ctrl+C unmounts. [Getting started](https://offworldnexus.github.io/flocon/getting-started/)
continues from there, and [Virtual machines](https://offworldnexus.github.io/flocon/virtual-machines/) shows how to
boot one from an image.

## Status

Flocon is young. The format of images may still change before 1.0, and a version refuses images it cannot read. Keep
backups.

## Contributing

Issues and pull requests live on [our forge](https://forge.offworld.nexus/OffworldNexus/flocon). The GitHub repository is
a mirror. See [Contributing](https://offworldnexus.github.io/flocon/contributing/).

## Licence

[Apache 2.0](LICENSE).
