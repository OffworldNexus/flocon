# Getting started

## Build

You need Linux, a recent stable Rust and a C compiler. SQLite is included.

```bash
git clone https://forge.offworld.nexus/OffworldNexus/flocon.git
cd flocon
cargo build --release
```

The program is `target/release/flocon`. To mount without being root, you also need `fusermount3`, from the `fuse3` package
of your distribution.

## Create an image

```bash
flocon mkfs disk.flocon --uid $(id -u) --gid $(id -g)
```

The options set who owns the root directory. By default that is root, with mode 755.

## Mount it

```bash
mkdir -p mnt
flocon mount disk.flocon mnt
```

Flocon stays in the foreground. Unmount with Ctrl+C, or with `fusermount3 -u mnt` from elsewhere. With `--daemonize`, the
command returns as soon as the files are there, and Flocon goes on in the background.

If programs still use the files, Ctrl+C hides the mount and waits for them. A second Ctrl+C stops at once: they get
errors, but what they wrote is saved.

Mounted by root, the files are visible to all users, according to their permissions. Mounted by anyone else, only that
user sees them.

## Check it

```bash
flocon check disk.flocon
```

Unmount first. This verifies the database and the filesystem inside it, and prints what is wrong. You should not need it after a crash:
the image recovers by itself when it is opened.

## Tune it

| Option | Default | Meaning |
| --- | --- | --- |
| `--cache` | 48 | Memory for the pages of the image, in MiB. The kernel keeps its own cache of your files on top. |
| `--threads` | 4 | Requests handled at the same time. |
| `--log-level` | `info` | `error`, `warn`, `info`, `debug` or `trace`. |
