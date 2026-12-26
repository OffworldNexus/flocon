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

- **One file.** Stop Flocon, copy the image, and you have a backup.
- **Really a filesystem.** Permissions, ACLs, hard links, extended attributes, sparse files, `O_TMPFILE`,
  atomic renames.
- **Crash-safe.** An operation is applied entirely or not at all, and `fsync` means it.
- **Two ways in.** FUSE for the host, virtio-fs for QEMU and other hypervisors.
- **Modest.** Memory is bounded by a setting, not by the size of your files.

## Getting started

Flocon runs on Linux. For now it is built from source, with a recent stable Rust and a C compiler:

```bash
git clone https://forge.offworld.nexus/OffworldNexus/flocon.git
cd flocon
cargo build --release
```

Create an image and mount it:

```bash
target/release/flocon mkfs disk.flocon --uid $(id -u) --gid $(id -g)
mkdir -p mnt
target/release/flocon mount disk.flocon mnt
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

[WTFPL](LICENSE).
