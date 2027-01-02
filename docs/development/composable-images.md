# Composable images: the approaches

This page belongs to [issue #33](https://forge.offworld.nexus/OffworldNexus/flocon/issues/33), part of the epic
[composable images (#9)](https://forge.offworld.nexus/OffworldNexus/flocon/issues/9). It names four ways to stack, fork
and clone images, what each one costs and what it cannot do, what throwaway prototypes measured, and which one it
recommends. **In short:** [approach 2](#recommendation), the base with references, if four things that are not designed
or not measured yet turn out well. The choice is the owner's.

Nothing in `src/` changes, and no format changes here.

**How sure the page is.**

- The figures of approach 0 are the baseline, from [stacked images with overlayfs](stacked-images.md): real mounts.
- The figures of approaches 1 to 3 come from [prototypes](#what-the-prototypes-measured) that are **only SQL on the
  tables of an image**. Nothing is mounted, nothing is in Flocon. Read them for what one approach costs against another,
  not as the speed of Flocon.
- What has no figure is a reading of the design. [What is not proven](#what-is-not-proven) lists the gaps.

## What a design must do

The goal of #9: each package is a small image, and many are mounted together as one filesystem. Nothing is extracted,
and an update only fetches the images that changed. The model to start from is a stack of read-only images with one
writable image on top. The owner's requirements and user stories:

- **Copy-on-write:** forks, snapshots and the like.
- **Cost:** none, or a small one, on ordinary use.
- **Stacking:** download 100 to 10,000 packages, stack them, and they are usable at once.
- **Clone in O(1):** clone a whole system in a time that does not depend on its number of files.
- **Delete a fork at once:** the physical cleanup runs in the background.

Open points of #9: how a deletion hides a file of a lower image; what a change to a large file copies; which image wins;
inode numbers and hard links across images; speed with hundreds of images.

Constraints from elsewhere:

- The approved [pipeline design](architecture.md#composed-images) puts composition **behind the front ends**: they ask
  for a file by its number and name, and do not know of layers.
- A small file takes only its bytes (a block may have any length, see [how it works](../how-it-works.md)).
- Plain SQL writes stay possible ([#142](https://forge.offworld.nexus/OffworldNexus/flocon/issues/142)).

This page assumes that **the image added last wins**. #9 does not say so, and the owner may choose another rule.

## Words used

- **Image:** one Flocon filesystem. Today, one SQLite file.
- **Stack:** images put together as one filesystem.
- **Top:** the writable image of a stack.
- **Copy-up:** the first change to a file of a lower image makes something for it in the top.
- **Whiteout:** a marker in the top that hides a name of a lower image.
- **Freeze:** make a top read-only, and keep it as a lower image.
- **Snapshot:** a frozen top, kept as it is.
- **Fork:** a snapshot plus a new top for one side.
- **Clone:** a copy of a whole system: both sides start from the same data and change apart.
- **O(1):** the time does not depend on the number of files.
- **Page:** the 4 KiB unit SQLite writes. "5 pages" means that a change wrote 20 KiB to the log.

## Approach 0: overlayfs over Flocon mounts (the baseline)

This is the present code. Each image is mounted by its own Flocon process, and overlayfs, the Linux filesystem that
stacks directories, puts them together under one writable directory.

**It does not fit the pipeline design**, which is why it has no prototype: it composes in the kernel, in front of the
front ends, with one whole pipeline per image. It stays here as the figure to beat.

- **Ordinary use:** a single image is unchanged. Under a stack of 10 to 5,379 images, on names of `usr/bin` picked at
  random: first `stat` 0.20 to 190 ms, second `stat` 4.2 to 429 µs, second read 76 to 566 µs (measured).
- **Package arrives:** the downloaded file is the package. It is mounted by its own process, and nothing is extracted.
  Measured: 92 ms to mount 10 images, 50 s for 5,379 (about 9 ms each). The stack is then mounted again: 0.23 s for
  1,000 images (measured).
- **Change to a file below:** the whole file is copied up. One byte written at the end of a 1 GiB file took 3.2 s and
  1 GiB of disk (measured).
- **Forks and snapshots:** a snapshot makes the top the highest read-only layer, and mounts the stack again with a new
  empty top. Freezing was not measured. Mounting an empty top alone took 1.8 ms with 10 images, 15 ms with 100 and
  76 ms with 500; with 1,000 and 5,379 it took 0.96 and 3.1 ms, but there the lower overlays were already mounted
  (measured). A fork is a second stack on the same lower layers. Each snapshot adds a layer.
- **Stacking 100 to 10,000:** slow to start, and the run for 10,000 stopped for lack of memory. Usable in 0.98 s for 100
  images and 9.9 s for 1,000. With 10,000 asked for, mounting stopped at 5,379 images, when the memory reached 90% of
  the container's 12 GiB: that stack was usable in 55 s and took 11.3 GiB, one process per image (all measured). One
  overlay takes 500 lower layers, so a longer stack needs two levels of overlay (measured).
- **Clone in O(1):** by freezing, O(1) in files (not measured), and each clone adds one layer to both sides. Copying the
  top instead grows with the changes: 114 ms for 32.7 MiB (measured).
- **Delete a fork at once:** yes. Renaming a top aside took 0.05 ms and removing it 23 ms for 32.7 MiB; unmounting a
  top took 22 ms (all measured, as separate steps). A frozen layer stays while another fork uses it: someone has to keep
  that count.
- **Plain SQL:** unchanged. A package written with SQL is a normal image.
- **Model change:** none.
- **Numbers and hard links:** overlayfs keeps inode numbers unique across layers with its `xino` option, and keeps hard
  links together on copy-up with its `index` option
  ([overlayfs docs](https://docs.kernel.org/filesystems/overlayfs.html)). Neither was tried on Flocon mounts. The same
  page says that once either was used, changing a lower layer, even unmounted, has undefined results. An update of a
  package would then be such a change. To be checked.

## Approach 1: layers in one store

One SQLite file holds several images. Each row belongs to a layer. A stack is an ordered list of layers. The aim: one
process and one connection, and no mount per image. It fits the pipeline: one image file, one writer.

**Hiding a lower name is still to be designed.** The `link` table cannot say it as it is: `child_id` must name an inode
(`not null`, with a foreign key). Proposed, and not tried: a name in the top that leads to a marker inode, like the
character device 0/0 of overlayfs, with a rule or a new column to tell it from a real device of that number. A directory
removed and made again also needs an "opaque" mark, or the merge shows the old names again.

- **Package arrives:** the downloaded package is read, and all its rows are written into the store under a new layer
  number. **This goes against "nothing is extracted": every byte of every package is read and written before its first
  use.** Measured: 47 to 50 s for 10,000 packages of 4.1 GiB, 4.4 s for a single file of 1 GiB. An update imports the
  new version as a new layer. The old one is removed in the background once nothing uses it.
- **Change to a file below:** the top gets its own inode row, which records its *origin*, the first inode it is a copy
  of. This row lists where each range of the file comes from: a block of its own, of the length written, or a reference
  to the same range in a lower layer. Nothing is read from below without such a row. So a truncation or a punched hole
  drops the rows of that range, and it reads as zeros, not as the old bytes, also when the file grows again. A copy of a
  copy takes over its rows. One byte of a 1 GiB file: 5 pages.
- **Forks and snapshots:** a snapshot freezes the top layer and opens a new one. A fork is a new stack with the same
  frozen layers and its own top. The list of layers is copied: one row per layer. No row of a file is copied.
- **Stacking 100 to 10,000:** one process, one connection. The names of a directory in all its layers are merged when it
  is first opened, and kept in memory, so this is done again at each mount: the first lookup in the `usr/bin` of 10,000
  packages, with its 20,000 names, took 0.23 s. The layers are rows of one file, not attached files: a connection
  [attaches](https://www.sqlite.org/limits.html) 10 databases by default and 125 at most.
- **Clone in O(1):** in files, yes. The list of layers is still copied: 20,000 rows and 14 ms for the two sides of a
  clone of 10,000 layers. Each clone adds one layer.
- **Delete a fork at once:** mark the fork's stack as deleted (1 page). Rows that no other stack uses are removed later.
- **Plain SQL:** a writer names the layer of each row and writes only to a top. To change a lower file, it writes the
  origin and the references itself. Not tried.
- **Model change (proposed):** the prototype keeps the layer in the top bits of `inode.id`, so **the keys, the `link`
  table and the triggers stay as they are**. It adds two columns (`inode.origin`, and `block.source` for references),
  three tables (`layer`, `stack`, `stack_layer`) and an index on `inode.origin`. Whiteouts and opaque directories come
  on top, and may need one more column. Why: a row must say which image it belongs to, and where its bytes are. Cost: a
  new format. As done today, images of format 5 would be refused, unless the owner decides that the import reads them.
  `inode.allocated` would not count referenced bytes: what `stat` shows is open.
- **Numbers and hard links:** the kernel is given the number of the origin, so a copy-up does not change the number.
  Every name still leads to the origin, and the highest copy of it in the stack is used, so all hard links see the
  change. How the link count is kept across layers is open. With 48 bits left for the id, there is room for 32,767
  layers, and every snapshot and every update takes one: they run out unless the numbers of removed layers are used
  again, which is not designed. **An `insert` into `inode` without an id lands in the highest layer of the store,** not
  in the writer's top, since SQLite takes the highest id plus one. Today Flocon (`src/store/inode.rs`) and SQL writers
  leave the id to SQLite: here both would have to choose it.

## Approach 2: a base with references (the owner's idea)

From #9. There are three things:

- **Packages:** normal images, each a file, never written again.
- **A base:** a normal image that takes every write.
- **The reference index,** in the base: for a directory that only one package has, one reference to that package's
  directory. For a directory with files of many packages, such as `/usr/bin`, one reference for each file. A reference
  is a pair (package, inode). The index also lists the packages in order, and the names that the base hides.

It fits the pipeline closely: a package has readers only, and the base has the writer. But each package in use needs a
connection of its own, and more than one if several readers read it at once.

- **Package arrives:** the downloaded file is the package: no data is copied or extracted. It is usable once its
  directories are in the index: one row for a directory no other package has, one row per file for a shared one.
  Measured: 7 s for 10,000 packages, an index of 1.4 MiB. A directory that a second package now also has is split into
  one row per file: 95 pages and 33 ms for a directory of 10,000 names. An update writes the rows of the new version
  into the writable base. A frozen base is never altered, so a snapshot still shows the old version, and the old package
  file stays while a base refers to it. **The index keeps only the package that wins a name.** To update or remove a
  package, the others that have its names must be found again: not designed.
- **Change to a file below:** the base gets an entry for the file, under (source, inode), where the source is a package
  or an older base. It lists every range of the file: its own blocks, of the length written, or a reference
  (source, inode, offset, length). One reference can cover the whole file until a change cuts it. A range with no row
  reads as zeros, so a cut or punched range never shows old bytes. One byte of a 1 GiB file: 5 pages. This part is not
  in #9.
- **Writing in a folder that only one package has: not designed.** The index holds one reference for the whole folder,
  so the base has no folder of its own to put a change in. A new name, a deletion or a rename there has nowhere to go,
  and a change of permissions there is neither designed nor tried. Splitting the reference into one row per name at the
  first such write, as for a shared folder, is the obvious answer. It is untried, also after a snapshot, when the
  reference is in a frozen base. Every write the prototype made was in `usr/bin`.
- **Forks and snapshots:** a snapshot freezes the base, and a new base takes the writes. A fork is a new base on the
  same frozen ones. A lookup that asks the bases one after the other slows down with each clone: 2 ms after 100. With
  the cache of approach 1 (merged directories kept in memory, and the changed files of every base read at mount) it
  takes 16 µs after 1, 10 and 100 clones (measured). The first lookup after a mount then takes 16 to 19 ms at 10,000
  packages. Each clone here changed the same file: what the cache costs with many changed files (its memory, and the
  time to read them at mount) is not measured.
- **Stacking 100 to 10,000:** one process. A package is opened when first used. **Listing `usr/bin` with the attributes
  (`ls -l`) opens every package:** at 10,000, that took 13 s the first time, and 10,000 connections use 1.8 GiB and
  30,000 open files (the run raised the limit on open files to allow it). A connection cannot attach that many
  databases.
- **Clone in O(1):** in files, yes. The base is frozen and both sides get a new one (50 to 100 ms to create two
  files). The index is not copied.
- **Delete a fork at once:** its own base is a file: rename it aside, remove it later. Frozen bases that another fork
  uses stay, and so do the packages.
- **Plain SQL:** packages are written as today. A writer of a base must also keep the index right. Hard: the rules are
  not written.
- **Model change (proposed):** package tables unchanged. A base has new tables for packages, references, hidden names
  and changed files, and blocks that can refer to (source, inode). Why: a base must say where its bytes come from. Cost:
  a new format for bases. There are no bases today, so none has to be rebuilt. Whether packages of format 5 are still
  read is the owner's decision.
- **Numbers and hard links:** the number is made from (source, inode). The entry for a changed file is kept under the
  same pair, so the number does not change, and every name of the file, in the package or in the base, finds the entry.
  The same must hold for a file first created in a base: after a snapshot, a change to it goes into a newer base. So
  its entry there is kept under (older base, inode), and its number must be made from (source, inode) from the start.
  Not tried. How the link count is added up across base and package is open.

## Approach 3: a copy-on-write tree shared by all images

The idea that #33 starts from. One store holds *nodes* for all images. A *data node* is the bytes of one block. A *list
node* lists the data nodes of a file. A *record node* holds a file's number and attributes, and points to its list. A
*directory node* holds a directory's number and attributes, and maps names to record or directory nodes. An image is a
root node. Each node counts who points to it, and one with no user is freed in the background. A node that several trees
use is never changed: the one that changes it copies it. It fits the pipeline: one store, one writer.

The record must be a node too. One row shared by all trees would let a write in a fork change the original.

Two names of one file cannot point at the same record node: a change through one would leave the other on the old one.
So for a file with several names, the directories hold its number, and each tree has a small map from number to record,
itself made of nodes. A change to such a file rewrites the map, not its directories.

Nodes may be named by a hash of their bytes, so that equal content is stored once. Numbers come from one counter for the
store, so records, and the directories above them, are never equal between two packages. Only data and list nodes can
be shared that way.

**The prototype changed two things in the design:**

- **A node that only one tree uses must be changed where it lies.** The first draft never changed a node. Then each
  further write to the same small file writes its path again: 71 to 76 pages with large directories split (below), and
  809 and 8,076 pages at 1,000 and 10,000 packages without. With directory and record nodes changed in place, but data
  and list nodes written new, it takes 17 to 23 pages. With the block changed where it lies too, it takes 3, against 2
  today. A node changed in place loses its hash.
- **A large directory must be split into several nodes.** After a clone, the first change in a `usr/bin` of 20,000
  names copied all of it: 7,940 pages (31 MiB) and 170 ms. Split into nodes of 128 names: 74 pages and 3 to 5 ms. Each
  other part is then copied when first touched: 100 files changed in one commit took 4,919 pages (19 MiB).

- **Package arrives:** the package is read, hashed, and written as nodes. Data and list nodes already there are not
  stored again. **This goes against "nothing is extracted": every package is read and written before its first use.**
  Measured: 80 to 83 s for 10,000 packages, then 0.7 s to merge the shared directories; 6 s for a single file of
  1 GiB.
- **Change to a file below:** the first change to a block that trees share writes the whole block again. A block is what
  was written: up to 1 MiB from Flocon, more if SQL wrote it so. One byte of a 1 GiB file: 271 to 275 pages (1.1 MiB).
  One byte in each of 1,000 files of 2 to 64 KiB, after a fork: 44 MiB, against 0.3 MiB in approach 1. The list of a
  large file is itself a small tree. A truncation or a hole makes a new list, and a shorter block where one is cut.
- **Forks and snapshots:** a snapshot is a row that names a root. A fork is a new root that points to the same nodes.
  Both are O(1), and by design reads cost the same as in the original.
- **Stacking 100 to 10,000:** one process. A directory that one package has is that package's node. Shared directories
  need merged nodes: 0.7 s and 32 MiB written for 10,000 packages. A new version of a package was added to the
  merged stack in 10 pages; removing names means merging again, or a step that is not designed.
- **Clone in O(1):** yes: one root reference is copied (2 rows).
- **Delete a fork at once:** dropping the root is one write. The counts below are lowered in the background.
- **Plain SQL:** the hardest. A writer must make nodes and keep counts. Core SQLite has
  [no hash function](https://www.sqlite.org/lang_corefunc.html), so a trigger cannot compute or check a node's hash. The
  writer itself can: the `sqlite3` command line has `sha3()` (checked with 3.46.1), and programs have hash libraries.
  Triggers could keep counts if each entry of a node is a row. Not tried.
- **Model change (proposed):** the largest. `link`, `block` and `inode` become nodes and counts. The prototype keeps the
  counts in a table apart from the bytes. Why nodes: every part of a tree must be shareable. Cost: a new format. As done
  today, images of format 5 would be refused, unless the owner decides that the import reads them. `inode.allocated`
  would still hold the bytes of the file's blocks, shared or not.
- **Numbers and hard links:** a record keeps its number through changes and forks. The link count is per tree. To copy a
  path, Flocon must find it from the file's number, with what it remembers from the lookups. Not designed, and neither
  the map above.

## What the prototypes measured

One throwaway script, `bench/compose.py`, writes approaches 1 to 3 as SQL on the tables of `src/store/schema.rs`,
triggers included. The packages are the images of the baseline: at 10,000, 4.1 GiB on disk. **Pages and rows** are what
a change writes, and do not depend on the machine. **Times** are SQLite called from Python, with the files in the page
cache. Commits did not flush the disk. No download, no FUSE, no Rust.

| | |
| --- | --- |
| Date | 2 January 2027, on base commit `4084b4c` |
| Machine | A DigitalOcean `c-8` virtual machine: Intel Xeon Platinum 8168, 8 vCPUs, 16 GB, ext4 |
| System | Debian 13, Linux 6.12.122, Python 3.15.3, SQLite 3.55.0 (not the version Flocon bundles) |
| Runs | Two. Pages and rows were equal, but for the large file of approach 3. Times are rounded; a range shows runs that differ |

### Stacking

| Packages | | 1. Layers | 2. Base and references | 3. Tree |
| ---: | --- | ---: | ---: | ---: |
| 100 | Get ready | 0.2 s | 0.1 s | 0.4 s |
| 1,000 | | 4.5 s | 0.7 s | 6.7 s + 0.04 s merge |
| 10,000 | | 47 to 50 s | 7 s | 80 to 83 s + 0.7 s merge |
| 10,000 | What is written | 3.6 GiB store | 1.4 MiB index | 3.6 GiB store |
| 100 | `ls -l /usr/bin` (200 names), then again | 4 ms, 2 ms | 40 ms, 3 ms | 1 ms |
| 1,000 | 2,000 names | 40 ms, 21 ms | 0.45 s, 30 ms | 12 ms |
| 10,000 | 20,000 names | 0.47 s, 0.23 s | 13 s, 0.3 s | 0.13 to 0.16 s |
| 10,000 | Memory | 11 MiB of merged names | 1.8 GiB of connections | not measured |

The first `ls -l` of approach 1 includes the merge of the directory. For comparison, one image of today's format with
20,000 names in a directory lists it in 0.15 to 0.17 s.

A lookup of a file of `usr/bin`, once what it needs is open: 11 to 16 µs in approach 1 and 10 to 16 µs in approach 2,
both with the merged directories in memory; 44 to 50 µs in approach 3 with split directories, whose prototype has no
cache and walks from the root each time; 19 to 23 µs in today's format. The first lookup after a mount costs more: 2 ms,
20 ms and 0.23 s in approach 1, and 0.7 ms, 2 ms and 16 ms in approach 2. In approach 2 a package not opened yet adds
0.2 to 0.6 ms.

Memory of approach 2 by packages open: 19 MiB at 100, 184 MiB at 1,000, 1.8 GiB at 10,000, with three open files each.
Opened as files that never change (`immutable`), one open file each and 1.5 GiB at 10,000.

### One change

Pages written for one change, committed alone, at 10,000 packages. Today's format, for comparison: 2 to overwrite a
byte, 7 to create a file.

| | 1. Layers | 2. Base | 3. Tree |
| --- | ---: | ---: | ---: |
| First change to a package file of 2 to 64 KiB (copy-up) | 5 | 5 | the whole file, and nodes |
| The same file again | 2 | 2 | 3 (see [approach 3](#approach-3-a-copy-on-write-tree-shared-by-all-images)) |
| Create a file in `usr/bin`, then a second one | 8, 7 | 7 | 58, 2 |
| One byte of a 1 GiB file | 5 | 5 | 271 to 275 |
| A new version of one package | 68 | 5 (update not designed) | 13 to import, 10 to add |

### Forks, at 10,000 packages

| | 1. Layers | 2. Base | 3. Tree |
| --- | ---: | ---: | ---: |
| Clone | 14 ms, 20,000 rows | 50 to 100 ms, two new files | under 4 ms, 2 rows |
| A lookup after 1, 10, 100 clones, directories in memory | 17, 17, 17 µs | 16, 16, 17 µs | not measured |
| The first lookup after a mount, 100 clones | 0.27 s | 19 ms | not measured |
| Delete: at once | 1 page, 3 ms at most | a rename, 0.1 ms | 1 page, 4 ms at most |
| Delete: later, for a fork of 32 MiB | 34 to 40 ms | 5 ms | 70 ms |
| Delete: later, for 4 GiB | 15 s | 0.5 s, one file | 27 to 28 s |

A file changed in each of 100 snapshots takes 60 µs to find in approach 1, and 7 µs in approach 2 with its cache.

### Run them

```bash
bin/heavy bash -c 'ulimit -n 100000 && bench/compose.py --dir /an/empty/directory --packages 100,1000,10000 --big-mib 1024'
```

One run took about eight minutes on the machine above; allow some 20 GiB of disk (estimate). On a busy machine, the idle
priority of `bin/heavy` makes the times meaningless.

## Comparison

At 10,000 packages, unless a row says otherwise. Approach 0 was measured as real mounts on another machine: do not read
its times against the others. The figures of 1 to 3 compare prototypes: they are not the speed of Flocon.

| | 0. overlayfs over mounts | 1. Layers in one store | 2. Base and references (#9) | 3. Copy-on-write tree |
| --- | --- | --- | --- | --- |
| Fits the pipeline | **No** | Yes | Yes, with a connection per package | Yes |
| Copy-on-write | Whole files | Ranges of a file | Ranges of a file | Whole blocks |
| Forks and snapshots | A layer each (not measured) | A layer each | A base each | A root each |
| Cost on ordinary use | First `stat` up to 190 ms at 5,379 | About as today | Opens packages; first `ls -l` of `usr/bin` 13 s | Writing a file again: 3 pages (today 2); more the first time |
| Package arrives | Mounted as it is | **Read and written whole first** | Kept as it is, indexed | **Read and written whole first** |
| Ready: 100 packages | 0.98 s | 0.2 s | 0.1 s | 0.4 s |
| Ready: 1,000 | 9.9 s | 4.5 s | 0.7 s | 6.7 s |
| Ready: 10,000 | Not reached: 5,379 in 12 GiB (55 s) | 47 to 50 s | 7 s | 80 to 84 s |
| Memory | 11.3 GiB at 5,379 | small (11 MiB of names) | up to 1.8 GiB | not measured |
| Clone in O(1) | By freezing (not measured) | 14 ms, copies the list of layers | 50 to 100 ms | Under 4 ms |
| Delete a fork at once | Yes | Yes, cleaned later | Yes, cleaned later | Yes, cleaned later |
| Large files: one byte of 1 GiB | Copies 1 GiB, 3.2 s | 5 pages | 5 pages | 271 to 275 pages, the first time for a shared block |
| Plain SQL | Unchanged | Moderate (not tried) | Hard (not tried) | Hardest (not tried) |
| Model change | None | Two columns, three tables, an index; whiteouts to design | Packages unchanged; new base tables | Largest |

No approach is best in every row.

- **2** is the only design that fits the pipeline and keeps packages as they are, and the quickest to get ready. It pays
  with one connection per package, a slow `ls -l` of a shared directory, a cache that must hold the changed files of
  every base for clones to stay cheap, and neither an update nor writing in a folder of one package is designed.
- **1** behaves like today's format once imported, and changes the model less than 3. It writes every package again, its
  clone copies the list of layers, and hiding a lower name is still to be designed.
- **3** clones and snapshots without making later lookups slower (by design). It writes every package again, rewrites
  whole blocks, needs split directories, and changes the model the most. It lists the large folder fastest (0.13 to 0.16
  s), with no cache.

## The open points of #9

- **Hiding a lower file.** 0: a whiteout of overlayfs. 1: a marker in the top, to be designed (`link` alone cannot). 2:
  a hidden name in the index, which has no place yet in a folder of one package. 3: the new directory node lacks the
  name; a merge done again needs a marker. None of 1 to 3 was tried.
- **What a change to a large file copies.** 0: the whole file. 1 and 2: the range written, as a block of that length.
  3: the block that holds it. [#10](https://forge.offworld.nexus/OffworldNexus/flocon/issues/10) was written when files
  were cut into 64 KiB blocks. Today a write is a block of its own length, so #10 does not set the unit in 1 and 2. It
  would count in 3, where a smaller block is a smaller rewrite.
- **Which image wins.** The one added last (this page's assumption).
- **Numbers and hard links.** See each approach. The link count across images is not settled in 1 and 2, and it is not
  tried in 0.
- **Speed with hundreds of images.** See [the tables](#what-the-prototypes-measured). The figure that grows worst is
  approach 2's listing of a shared directory. Approaches 1 and 2 also pay for their merged directories at each mount.

### A file changed locally, when its package is updated

- **0:** the copy in the top hides the new version: the local change stays, and the new file is not seen. The warning on
  `index` and `xino` above applies.
- **1:** the copy refers to ranges of the old layer. The old layer must stay while it does. It must never take those
  ranges from the new version. The name now leads to the new file, which has another origin, so **the local change
  would drop out of sight**.
- **2:** the same: the entry is kept under the old package, and the names now lead to the new one.
- **3:** the change is in the fork's own tree. Merging the new version must carry it over.

In 1 and 2 this also hits files that the update did not change, and changes of mode or owner: every file of a new
version has a new number. Keeping the local file, as 0 does, or showing the new one is a choice for the owner. For 1 to
3, keeping it needs a step of the update that this page has not designed.

## What is not proven

- **Anything in Flocon:** FUSE and virtio-fs, Rust, flushes, a crash, several writers and readers at once.
- **A slow disk.** Writing every package again (1 and 3) writes 1 GiB for a 1 GiB file.
- **Real packages.** These are made up, with small files, and all share the same few directories.
- **Plain SQL** in 1 to 3: no trigger was written.
- **Extended attributes, hard links, link counts, renames, whiteouts, opaque directories, removing a package,** in 1
  to 3.
- **Writing in a folder that only one package has** (approach 2): creating, deleting, renaming, changing permissions.
- **A file created in a base and changed after a snapshot** (approach 2).
- **Approach 2 with the attributes kept in the index,** so that `ls -l` opens no package.
- **Approach 2's cache with many changed files:** its memory, and the time to read them at mount.
- **Approach 3 with a cache, or after many clones,** its memory, its map for hard links, and how it finds a path from a
  number.

## Recommendation

**Approach 2, the base with references,** the owner's own idea, on the conditions below.

Why:

- It is the only approach that fits the pipeline and uses a package as it was downloaded. 1 and 3 read and write every
  package before its first use, and 0 composes in front of the front ends.
- It is the quickest to get ready of the three that fit: 0.7 s for 1,000 packages and 7 s for 10,000, against 4.5 s and
  47 to 50 s for 1, and 7 s and 80 to 84 s for 3.
- A change to a large file writes the range changed (5 pages for one byte), and a fork is deleted by renaming a file.
- Package tables stay as they are. The new tables are those of a base, and there is no base to convert.

What it costs, as prototyped:

- **Listing a shared directory with attributes opens every package in it.** The first `ls -l` of `usr/bin` takes 0.45 s
  and 184 MiB of connections at 1,000 packages, and 13 s and 1.8 GiB at 10,000. That is not a small cost on ordinary
  use, and it comes back after every start, at the first such listing.
- Lookups stay as fast after 100 clones only with merged directories in memory, and with the changed files of every base
  read at mount. **With many changed files, the memory and the mount time of that cache are not measured.**

To settle before building it:

1. **The attributes of shared files in the index,** so that `ls -l` opens no package: not tried. Packages whose contents
   are read still need a connection each; closing the idle ones is not tried either.
2. **The update and the removal of a package:** not designed. The index must know every package that has a name, not
   only the one that wins it.
3. **The cache with many changed files:** its memory and its mount time, measured.
4. **Writing in a folder that only one package has:** creating, deleting, renaming and changing permissions there are
   not designed. A split of the folder's reference at the first write is untried, also after a snapshot.

The update also has to answer what happens to [a file changed
locally](#a-file-changed-locally-when-its-package-is-updated). As sketched, in 1 and 2 alike, the change drops out of
sight, also for a file that the update did not change, and for its mode and owner. A file first created in a base and
changed after a snapshot needs its entry and its number keyed by (source, inode).

**If one of the four goes badly, approach 1** is the next choice: ordinary use about as today. It is ready in 4.5 s for
1,000 packages and 47 to 50 s for 10,000, paid once, when the packages are added: a later start only merges names again
(0.23 s at the first lookup in `usr/bin` of 10,000 packages). At 10,000, its first `ls -l` of `usr/bin` takes 0.47 s
with 11 MiB of names, and a clone 14 ms (50 to 100 ms in approach 2). Images made today would be refused unless an
import reads them, where approach 2 leaves packages as they are. It has its own gaps: whiteouts are not designed (and
deleting a file of a package was not tried in approach 2 either), layer numbers run out unless they are used again, and
an `insert` into `inode` without an id lands in the highest layer.

**Not 3:** it is the slowest to get ready of the three, rewrites whole blocks and changes the model the most. What it
gains: a clone of a few milliseconds, by design no cost that grows with the clones, and the fastest listing of the large
folder (0.13 to 0.16 s), with no cache.

**Not 0:** it does not fit the pipeline. Of 10,000 images, 5,379 mounted within the 12 GiB of memory of the test
container. The limit was that machine's; the memory used, for one process per image, is the approach's.

This recommends a direction, not a format. The tables of a base are the owner's data model, and are asked for on their
own before any of them is built.

## Sources

- [Overlayfs, Linux kernel documentation](https://docs.kernel.org/filesystems/overlayfs.html): whiteouts, `index`,
  `xino`, changes to underlying filesystems.
- [SQLite limits](https://www.sqlite.org/limits.html): attached databases.
- [SQLite core functions](https://www.sqlite.org/lang_corefunc.html): no hash is listed.
- [Stacked images with overlayfs](stacked-images.md): the baseline.
- [How it works](../how-it-works.md), [architecture](architecture.md) and `src/store/schema.rs`: the current model and
  the design of the engine.
