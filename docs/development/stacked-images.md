# Stacked images with overlayfs

Flocon's first goal is composable images: each package is a small image, and many are mounted together as one file
system ([issue #9](https://forge.offworld.nexus/OffworldNexus/flocon/issues/9)). Linux can already do a form of this.
Mount every image, then stack the mounts with overlayfs, with one writable layer on top. This page measures that, as the
baseline any design has to beat.

!!! warning "Early figures"

    One run on one machine. Take them with a grain of salt: read the orders of magnitude, not the digits.

## In short

-   A stack of 10 images is usable in under 0.1 s, one of 1,000 in 8 s, and one of 10,000 in 106 s. Most of that time
    goes into mounting the images one after the other.
-   The first lookup of a name gets slower as the stack gets deeper: 0.18 ms on average with 10 images, 31 ms with
    1,000, 358 ms with 10,000.
-   Every image has its own Flocon process. With 10,000 images the stack takes about 18 GiB of memory.
-   Changing one byte of a 1 GiB file copies the whole GiB.
-   Overlayfs has no clone of its own. The one measured here is a copy of the writable layer: for 32.7 MiB of changes,
    it took 122 ms and as much disk again. A way that copies nothing is described below, and was not measured.

## What was measured

Each image stands for a package. It holds a number of small files of its own (20 files of 3,000 bytes, both as
medians), two files in `usr/bin`, which every image adds to, and one library whose name comes back every 64 images.
10,000 images hold 326,000 files and 3.4 GiB of data, and take 4.1 GiB of disk.

Each image is mounted by its own Flocon process. The mounts are stacked read-only with overlayfs. One overlay takes 500
layers at most, so a bigger stack is cut into overlays of 500, under one more overlay: two levels.

Before each mount, the page cache of the image files is dropped, and every Flocon process is new: neither the data nor
the names are cached in the stack.

Up to 1,000 images each stack was measured three times, and the times of the image stacks are medians. For plain
directories, usable, `readdir`, the first `stat` and the first read come from the first repeat only, since later ones
find more cached. The Flocon processes and the memory before the mounts also come from the first repeat. 10,000 images
were measured once. 500, the limit of one overlay, is measured too.

The same stacks were also built from plain directories, with no Flocon, to tell what overlayfs costs by itself.

| | |
| --- | --- |
| Date | 29 December 2026 |
| Flocon | 0.2.0, release build of commit `df77f67`, which is also the commit of the suite |
| Machine | A DigitalOcean `c-16` virtual machine, rented for this run: Intel Xeon Platinum 8168, 16 vCPUs, 32 GiB |
| System | Debian, Linux 6.12.122, ext4 on the virtual disk |
| Container | 8 CPUs, 28 GiB of memory, at most 200,000 processes and threads |

The way Flocon stores writes may change
([issue #125](https://forge.offworld.nexus/OffworldNexus/flocon/issues/125)), so the figures hold for this commit.

## Getting a stack ready

"Usable" is the time to mount every image, mount the stack, and read one file of the top image and one of the bottom one
(the first access). `readdir` then lists `usr/bin`, which has two names per image.

| Images | Overlay levels | Mount the images | Mount the stack | First access | Usable | `readdir` of `usr/bin` |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | 1 | 73 ms | 2.5 ms | 8.9 ms | **84 ms** | 2.0 ms |
| 100 | 1 | 0.75 s | 25 ms | 79 ms | **0.85 s** | 23 ms |
| 500 | 1 | 4.1 s | 0.13 s | 0.38 s | **4.6 s** | 0.11 s |
| 1,000 | 2 | 7.3 s | 0.25 s | 0.75 s | **8.3 s** | 0.22 s |
| 10,000 | 2 | 95 s | 2.7 s | 8.1 s | **106 s** | 2.3 s |

Taking the stack down is quick (32 ms at most). Unmounting the images takes 24 ms for 10 of them and 208 s for 10,000.

## Looking up and reading files

Times per file, over up to 200 names of `usr/bin` picked at random. The second time, the name and the data are cached.

| Images | First `stat` | Second `stat` | First read | Second read |
| ---: | ---: | ---: | ---: | ---: |
| 10 | 0.18 ms | 4 µs | 0.71 ms | 85 µs |
| 100 | 2.4 ms | 10 µs | 0.93 ms | 105 µs |
| 500 | 15 ms | 31 µs | 1.3 ms | 138 µs |
| 1,000 | 31 ms | 58 µs | 1.2 ms | 184 µs |
| 10,000 | 358 ms | 818 µs | 4.4 ms | 995 µs |

Overlayfs looks for a name in one layer after the other, so the first `stat` depends on how deep the file is. These are
averages over random depths. The second `stat` also gets slower with depth. We have not checked why.

With plain directories as layers, and no Flocon:

| Layers | Usable | `readdir` | First `stat` | Second `stat` | First read | Second read |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 10 | 1.5 ms | 0.08 ms | 17 µs | 3.0 µs | 0.36 ms | 20 µs |
| 100 | 3.0 ms | 0.48 ms | 70 µs | 3.5 µs | 0.41 ms | 24 µs |
| 500 | 8.7 ms | 2.7 ms | 0.30 ms | 3.7 µs | 0.48 ms | 24 µs |
| 1,000 | 15 ms | 5.7 ms | 0.58 ms | 4.3 µs | 0.43 ms | 27 µs |
| 10,000 | 170 ms | 70 ms | 11 ms | 4.9 µs | 1.1 ms | 27 µs |

The two comparisons are not on equal terms. The disk's file system still has the names of the directories in memory,
while a stack of images starts with none. Do not read the gap as the cost of Flocon alone.

## Memory

The memory of the container: the processes, and what the kernel allocated for them. The page cache is not counted.
The memory of the Flocon processes is mostly inside that total, so do not add the two. It is only roughly a part of it:
it is their proportional set size, which also counts pages of files such as the program itself, and it was read right
after the mounts.

| Images | Before the mounts | With the stack, after use | Flocon processes | Directories instead, after use |
| ---: | ---: | ---: | ---: | ---: |
| 10 | 35 MiB | 53 MiB | 18 MiB | 35 MiB |
| 100 | 42 MiB | 221 MiB | 134 MiB | 44 MiB |
| 500 | 76 MiB | 944 MiB | 652 MiB | 84 MiB |
| 1,000 | 122 MiB | 1.8 GiB | 1.3 GiB | 140 MiB |
| 10,000 | 846 MiB | 17.7 GiB | 12.7 GiB | 1.0 GiB |

That is about 1.7 MiB per image. Each process takes about 1.3 MiB of its own (proportional set size) and runs 8 threads:
80,000 threads for 10,000 images. A container with a low limit on threads stops long before it runs out of memory.

## The writable layer

A new writable layer is an empty directory and a mount. Nothing is copied. Each figure is a single measurement.

| Images | Create and mount | Unmount |
| ---: | ---: | ---: |
| 10 | 2.0 ms | 5.8 ms |
| 100 | 19 ms | 20 ms |
| 500 | 85 ms | 80 ms |
| 1,000 | 0.9 ms | 119 ms |
| 10,000 | 6.5 ms | 8.9 ms |

Above 500 images, the lower overlays are already mounted and only the top one is new. That is why the time drops.

Then, on a stack of 1,000 images, the first byte of 1,000 files of `usr/bin` was changed, and the writable layer was
cloned and deleted. Overlayfs copies a file to the writable layer on its first change (a copy-up).

| Step | Time | Disk |
| --- | ---: | ---: |
| First `stat` of the 1,000 files | 30 s | |
| Change one byte in each: 1,000 copy-ups | 3.8 s | +32.7 MiB |
| Clone: copy the writable layer (`cp -a --reflink=never`) | 122 ms | +32.7 MiB |
| Mount the stack with the clone, lower overlays already mounted | 0.9 ms | |
| Delete the clone at once: rename it aside | 0.05 ms | |
| Then remove it (`rm -rf`) | 23 ms | -32.7 MiB |
| Or delete the writable layer in place (`rm -rf`) | 24 ms | -32.7 MiB |
| Unmount the writable layer | 48 ms | |

## Large files

Four large files in an image of their own, that image alone under a writable layer. One byte is written at the end of
each file, twice.

| File | First write | Disk added | Second write |
| ---: | ---: | ---: | ---: |
| 1 MiB | 45 ms | 1 MiB | 0.05 ms |
| 16 MiB | 73 ms | 16 MiB | 0.05 ms |
| 256 MiB | 0.73 s | 256 MiB | 0.05 ms |
| 1 GiB | 3.1 s | 1 GiB | 0.05 ms |

With the `metacopy=on` option, a `chmod` of the 1 GiB file took 0.4 ms and copied no data. The first write after it
still took 2.7 s and copied the whole GiB: the option delays the copy, it does not avoid it.

## What overlayfs cannot do

Measured here:

-   **Copy only what changed.** A change to a file of a read-only layer copies the whole file.
-   **Clone.** It has no snapshot or clone of its own. The clone above is a copy of a directory, and took as much disk
    again as the changes (measured at one size). Another way, not measured: unmount, make the writable layer the top
    read-only one, and give each clone a new empty layer. Nothing is copied, but the stack is mounted again and grows by
    a layer each time.
-   **Take any number of layers in one overlay.** It takes 500. With the older `mount` call, whose options must fit in
    4 KiB, we got 151 with our paths.

From the kernel source, not measured:

-   **Stack overlays more than two deep.** Linux allows two levels (`FILESYSTEM_MAX_STACK_DEPTH` in
    [`include/linux/fs.h`](https://github.com/torvalds/linux/blob/v6.12/include/linux/fs.h)). A stack of more than 500
    layers uses both, so nothing else can then use it as a layer of its own.

From the
[kernel documentation](https://docs.kernel.org/filesystems/overlayfs.html), not measured:

-   **Change the stack while it is mounted.** Updating one image means unmounting the stack and mounting it again.
-   **Behave like one file system everywhere.** Without the `index` option, changing a file that has several hard links
    separates them. Without `redirect_dir`, renaming a directory of a read-only layer fails.

Some of what composable images need does work. When two images hold the same file, the top one wins, and the run checks
it.

## What these figures do not show

-   This is one virtual machine with a virtual disk. 10,000 images were run once.
-   The images are made up. Real packages differ in number and size of files.
-   The images were mounted one at a time. Mounting several at once was not tried.
-   "Cold" is not a reboot: the disk's file system still knows where the image files are.
-   Some of the 1,000 files looked up before the copy-ups were already cached. The earlier steps had looked up 200 of
    the 2,000 names, so we expect about 100.
-   The changes, the clone and the deletions come from one of the three repeats.
-   The large files were read from a warm cache, as their image had just been written, and had a single layer under the
    writable one, not a deep stack.
-   Clone and delete times end when `cp` and `rm` return, before everything has reached the disk.
-   The disk was ext4, which cannot share blocks between files. A clone on XFS or Btrfs (`cp --reflink`) was not
    measured.
-   Nothing here tests concurrent access, or what survives a crash.

## Run it yourself

[The benchmark suite](benchmarks.md#stacked-images) describes the command. This page comes from `bench/run image`, then:

```bash
bin/heavy bash -c 'cargo build --release && FLOCON_BIN=$CARGO_TARGET_DIR/release/flocon bench/run stack --layers 10,100,1000,10000 --cpus 8 --memory 28g --pids-limit 200000 --out bench/results/stack'
```

Use a machine with that much memory free. `--memory 28g` only limits the container: it does not protect a host that has
less to give.
