# Composable images: the approaches

This page is step S1 of [issue #33](https://forge.offworld.nexus/OffworldNexus/flocon/issues/33), part of the epic
[composable images (#9)](https://forge.offworld.nexus/OffworldNexus/flocon/issues/9). It names four ways to stack, fork
and clone images, what each one costs and what it cannot do. It does not choose. The choice, and the question for the
owner, come in S3.

Nothing in `src/` changes, and no format changes here.

**How sure the page is.** "Measured" figures are the baseline, from [stacked images with overlayfs](stacked-images.md):
one run on one machine. "Estimate" is arithmetic. Approaches 1 to 3 are designs on paper: nothing in them is built or
measured. What is said of them is a reading of the design, to be proven.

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

Two constraints from elsewhere: a small file takes only its bytes (a block may have any length, see
[how it works](../how-it-works.md)), and plain SQL writes stay possible
([#142](https://forge.offworld.nexus/OffworldNexus/flocon/issues/142)).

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

## Approach 0: overlayfs over Flocon mounts (the baseline)

This is the present code. Each image is mounted by its own Flocon process, and overlayfs, the Linux filesystem that
stacks directories, puts them together under one writable directory.

- **Ordinary use:** a single image is unchanged. Under a stack of 10 to 10,000 images, on names of `usr/bin` picked at
  random: first `stat` 0.18 to 358 ms, second `stat` 4 to 818 µs, second read 85 to 995 µs (measured).
- **Package arrives:** the downloaded file is the package. It is mounted by its own process, and nothing is extracted.
  Measured: 73 ms to mount 10 images, 95 s for 10,000 (7 to 10 ms each). The stack is then mounted again: 0.25 s for
  1,000 images (measured).
- **Change to a file below:** the whole file is copied up. One byte written at the end of a 1 GiB file took 3.1 s and
  1 GiB of disk (measured).
- **Forks and snapshots:** a snapshot makes the top the highest read-only layer, and mounts the stack again with a new
  empty top. **Freezing was not measured.** Mounting an empty top alone took 2.0 ms with 10 images, 19 ms with 100 and
  85 ms with 500; with 1,000 and 10,000 it took 0.9 and 6.5 ms, but there the lower overlays were already mounted
  (measured). A fork is a second stack on the same lower layers. Each snapshot adds a layer.
- **Stacking 100 to 10,000:** it works, but it is slow to start: usable in 0.85 s for 100 images, 106 s for 10,000
  (measured, mostly mounting). Memory: 17.7 GiB at 10,000, one process per image (measured). One overlay takes 500
  lower layers, so a longer stack needs two levels of overlay (measured).
- **Clone in O(1):** by freezing, O(1) in files (not measured), and each clone adds one layer to both sides. Copying the
  top instead grows with the changes: 122 ms for 32.7 MiB (measured).
- **Delete a fork at once:** yes. Renaming a top aside took 0.05 ms and removing it 23 ms for 32.7 MiB; unmounting a
  top took 48 ms (all measured, as separate steps). A frozen layer stays while another fork uses it: someone has to keep
  that count.
- **Plain SQL:** unchanged. A package written with SQL is a normal image.
- **Model change:** none.
- **Numbers and hard links:** overlayfs keeps inode numbers unique across layers with its `xino` option, and keeps hard
  links together on copy-up with its `index` option
  ([overlayfs docs](https://docs.kernel.org/filesystems/overlayfs.html)). Neither was tried on Flocon mounts. The same
  page says that once either was used, changing a lower layer, even unmounted, has undefined results. An update of a
  package would then be such a change. To be checked.

## Approach 1: layers in one store

One SQLite file holds several images. Each row of `inode`, `link`, `block` and `xattr` belongs to a layer, and is found
by (layer, id). A stack is an ordered list of layers. A whiteout is a `link` row with no child. The aim: one process and
one connection, and no mount per image.

- **Ordinary use:** each file found also needs a search for a newer copy of it (below). Not proven.
- **Package arrives:** the downloaded package is read, and all its rows are written into the store under a new layer
  number. Ids do not change, since the key has the layer. **This goes against "nothing is extracted" and "usable at
  once": every byte of every package is read and written before its first use.** An update imports the new version as a
  new layer. The old one is removed in the background once nothing uses it.
- **Change to a file below:** the top gets its own inode row, which records its *origin*, the first inode it is a copy
  of. This row lists where each range of the file comes from: a block of its own, of the length written, or a reference
  to the same range in a lower layer. Nothing is read from below without such a row. So a truncation or a punched hole
  drops the rows of that range, and it reads as zeros, not as the old bytes, also when the file grows again. The cost is
  rows, not the bytes of the file. A copy of a copy takes over its rows.
- **Forks and snapshots:** a snapshot freezes the top layer and opens a new one. A fork is a new stack with the same
  frozen layers and its own top. The list of layers is copied: one row per layer. No row of a file is copied.
- **Stacking 100 to 10,000:** one process, one connection. The names of a directory in all its layers are merged when it
  is first opened, and kept in memory, so this is done again at each mount. Estimate: `usr/bin` of 10,000 images has
  20,000 names. The layers are rows of one file, not attached files: a connection
  [attaches](https://www.sqlite.org/limits.html) 10 databases by default and 125 at most.
- **Clone in O(1):** in files, yes. The list of layers is still copied: 10,000 rows for 10,000 layers. Each clone adds
  one layer.
- **Delete a fork at once:** mark the fork's stack as deleted. Rows that no other stack uses are removed later.
- **Plain SQL:** a writer names the layer of each row and writes only to a top. To change a lower file, it writes the
  origin and the references itself.
- **Model change:** a layer column on `inode`, `link`, `block` and `xattr`, with keys of (layer, id). An origin on
  `inode`, the child's layer on `link`, and a source layer and inode on `block` for references. New tables for layers
  and stacks. Why: a row must say which image it belongs to, and where its bytes are. Cost: a new format. As done today,
  images of format 5 would be refused, so every image is rebuilt. `inode.allocated` would not count referenced bytes:
  what `stat` shows is open.
- **Numbers and hard links:** the kernel is given a number made from the origin, for example the layer in the top 16
  bits and the id in the low 48. So a copy-up does not change the number. Every name still leads to the origin, and the
  highest copy of it in the stack is used, so all hard links see the change. How the link count is kept across layers
  is open.

## Approach 2: a base with references (the owner's idea)

From #9. There are three things:

- **Packages:** normal images, each a file, never written again.
- **A base:** a normal image that takes every write.
- **The reference index,** in the base: for a directory that only one package has, one reference to that package's
  directory. For a directory with files of many packages, such as `/usr/bin`, one reference for each file. A reference
  is a pair (package, inode). The index also lists the packages in order, and the names that the base hides.

Packages stay as they are, so a reference never changes under its holder.

- **Ordinary use:** a lookup reads the index, then the package, and asks each base for a change to the file. Not proven.
- **Package arrives:** the downloaded file is the package: no data is copied or extracted. It is usable once its
  directories are in the index: one row for a directory no other package has, one row per file for a shared one. A
  directory that a second package now also has is split into one row per file. An update writes the rows of the new
  version into the writable base. A frozen base is never altered, so a snapshot still shows the old version, and the old
  package file stays while a base refers to it.
- **Change to a file below:** the base gets an entry for the file, under its (package, inode). It lists every range of
  the file: its own blocks, of the length written, or a reference (source, inode, offset, length), where the source is a
  package or a frozen base. One reference can cover the whole file
  until a change cuts it. A range with no row reads as zeros, so a cut or punched range never shows old bytes. The cost
  is rows, not the bytes of the file. This part is not in #9, and it is the design to check.
- **Forks and snapshots:** a snapshot freezes the base, and a new base takes the writes. A fork is a new base on the
  same frozen ones. A lookup asks the bases from the newest, one search each.
- **Stacking 100 to 10,000:** one process. The index is built in a time that grows with the names in shared directories.
  A package is opened when first used, with **a connection for each package in use**: at worst 10,000, each with at
  least one open file, a page cache and a copy of the schema. Their memory is not measured, and must be compared with
  the 17.7 GiB of approach 0. A connection cannot attach that many databases.
- **Clone in O(1):** in files, yes. The base is frozen and both sides get a new one. The index is not copied. Each clone
  adds one base to search.
- **Delete a fork at once:** its own base is a file: rename it aside, remove it later. Frozen bases that another fork
  uses stay, and so do the packages.
- **Plain SQL:** packages are written as today. A writer of a base must also keep the index right. Hard: the rules are
  not written.
- **Model change:** package tables unchanged. A base has new tables for packages, references, hidden names and changed
  files, and blocks that can refer to (package, inode). Why: a base must say where its bytes come from. Cost: a new
  format for bases. There are no bases today, so none has to be rebuilt. Whether packages of format 5 are still read is
  the owner's decision.
- **Numbers and hard links:** the number is made from (package, inode). The entry for a changed file is kept under the
  same pair, so the number does not change, and every name of the file, in the package or in the base, finds the entry.
  How the link count is added up across base and package is open.

## Approach 3: a copy-on-write tree shared by all images

The idea that #33 starts from. One store holds *nodes* for all images. A node is never changed: a change writes new
nodes. A *data node* is the bytes of one block. A *list node* lists the data nodes of a file. A *record node* holds a
file's number and attributes, and points to its list. A *directory node* holds a directory's number and attributes, and
maps names to record or directory nodes. An image is a root node. Each node counts who points to it, and one with no
user is freed in the background.

The record must be a node too. One row shared by all trees would let a write in a fork change the original.

Two names of one file cannot point at the same record node: a change through one would leave the other on the old one.
So for a file with several names, the directories hold its number, and each tree has a small map from number to record,
itself made of nodes. A change to such a file rewrites the map, not its directories.

Nodes may be named by a hash of their bytes, so that equal content is stored once. Numbers come from one counter for the
store, so records, and the directories above them, are never equal between two packages. Only data and list nodes can
be shared that way.

- **Ordinary use:** every change to a file with one name, its times included, writes a new record and **one directory
  node for each level of its path**, beside its data and list nodes. A directory node holds all its names: about 40 KB
  for 1,000 names (estimate), unless large directories are split. A new copy of a directory node that keeps the old one
  also raises the count of every node it names. A single image pays this too.
- **Package arrives:** the package is read, hashed, and written as nodes. Data and list nodes already there are not
  stored again. **This goes against "nothing is extracted" and "usable at once": every package is read and written
  before its first use.** An update is the same import.
- **Change to a file below:** a node is never changed, so the block that holds the changed byte is written again whole.
  A block is what was written: up to 1 MiB from Flocon, more if SQL wrote it so. So one byte changed in a 1 GiB file
  writes up to 1 MiB (or that bigger block), list nodes and the path. The list of a large file is itself a small tree,
  so that not all of it is rewritten. A truncation or a hole makes a new list, and a
  shorter block where one is cut, so no old byte shows through.
- **Forks and snapshots:** a snapshot is a row that names a root. A fork is a new root that points to the same nodes.
  Both are O(1), and reads cost the same as in the original. The cost comes with each first change, which copies a path.
- **Stacking 100 to 10,000:** one process. A directory that one package has is that package's node. Shared directories
  need merged nodes, built when first opened, in a time that grows with their names. A lookup reads one node per level,
  3 or 4 for the baseline's small images (estimate).
- **Clone in O(1):** yes: one root reference is copied.
- **Delete a fork at once:** dropping the root is one write. The counts below are lowered in the background.
- **Plain SQL:** the hardest. A writer must make nodes and keep counts. Core SQLite has
  [no hash function](https://www.sqlite.org/lang_corefunc.html), so a trigger cannot compute or check a node's hash. The
  writer itself can: the `sqlite3` command line has `sha3()` (checked with 3.46.1), and programs have hash libraries.
  Triggers could keep counts if each entry of a node is a row.
- **Model change:** the largest. `link`, `block` and `inode` become nodes and counts. Why: every part of a tree must be
  shareable. Cost: a new format, and every image is rebuilt. `inode.allocated` would still hold the bytes of the file's
  blocks, shared or not.
- **Numbers and hard links:** a record keeps its number through changes and forks. The link count is per tree. Finding
  the path of a file from its number, to copy it, relies on what Flocon remembers from the lookups. Not designed.

## Comparison

| | 0. overlayfs over mounts | 1. Layers in one store | 2. Base and references (#9) | 3. Copy-on-write tree |
| --- | --- | --- | --- | --- |
| Ordinary use | Under a stack: first `stat` 0.18–358 ms, second 4–818 µs, second read 85–995 µs (measured) | A search for a newer copy of each file | A search in each base for each file | Each change writes one directory node per level of the path, about 40 KB per 1,000-name directory (estimate) |
| Package arrives | Mounted as it is, 7–10 ms each (measured) | **Read and written whole before use** | Kept as it is; index rows added | **Read and written whole before use** |
| Change to a large file | Whole file: 3.1 s for 1 GiB (measured) | New block and references | New block and references | The whole block (up to 1 MiB, more from SQL), lists and path |
| Forks, snapshots | Freeze (not measured); one more layer each | Freeze; one more layer each | Freeze; one more base each | A root reference |
| Stacking 100 to 10,000 | 0.85 s to 106 s; 17.7 GiB at 10,000 (measured) | One connection; merge at each mount | Up to 10,000 connections; index to build | One connection; merged nodes to build |
| Clone in O(1) | In files, by freezing (not measured); one more layer per clone | In files; one more layer per clone | In files; one more base per clone | One root reference |
| Delete a fork | At once (measured) | A mark, then background | A rename, then background | Drop the root, then background |
| Plain SQL | Unchanged | Moderate | Hard | Hardest |
| Model change | None | Layers on four tables | Packages unchanged; new base tables | Largest |

Cells without "measured" are not proven.

No approach is best in every row. By freezing or by a root reference, all four can clone in O(1) in files. In 0, 1 and 2
each clone adds a layer or a base that lookups may have to search; 3 does not grow that way. Only 0 and 2 use a package
without first rewriting it. Only 0 needs no new code in Flocon, and only 0 is measured.

## The open points of #9

- **Hiding a lower file.** 0: a whiteout of overlayfs. 1: a `link` row with no child. 2: a hidden name in the index.
  3: the new directory node lacks the name; a merge done again needs a marker.
- **What a change to a large file copies.** 0: the whole file. 1 and 2: the range written, as a block of that length.
  3: the block that holds it. [#10](https://forge.offworld.nexus/OffworldNexus/flocon/issues/10) was written when files
  were cut into 64 KiB blocks. Today a write is a block of its own length, so #10 does not set the unit in 1 and 2. It
  would count in 3, where a smaller block is a smaller rewrite.
- **Which image wins.** The one added last (this page's assumption).
- **Numbers and hard links.** See each approach. The link count across images is not settled in 1 and 2, and it is not
  tried in 0.
- **Speed with hundreds of images.** Only 0 is measured.

### A file changed locally, when its package is updated

- **0:** the copy in the top hides the new version: the local change stays, and the new file is not seen. The warning on
  `index` and `xino` above applies.
- **1:** the copy refers to ranges of the old layer. The old layer must stay while it does. It must never take those
  ranges from the new version. The name now leads to the new file, which has another origin, so **the local change
  would drop out of sight**.
- **2:** the same: the entry is kept under the old (package, inode), and the names now lead to the new one.
- **3:** the change is in the fork's own tree. Merging the new version must carry it over.

Keeping the local file, as 0 does, or showing the new one is a choice for the owner. For 1 to 3, keeping it needs a step
of the update that this page has not designed.

## What S2 must measure

Each of these helps decide between the approaches.

1. Lookup time by depth of stack and size of merged directories, for 1 to 3, at 100, 1,000 and 10,000 images.
2. Time to merge or index the shared directories at 10,000 images (`usr/bin` has 20,000 names).
3. Arrival and update of a package: time and bytes written, for 1 to 3.
4. One byte changed in a 1 GiB file: bytes and rows written in 1 to 3, against the 1 GiB of 0.
5. Freeze, fork and clone: the time of each, and lookups after 1 and after 100 of them. For 0 too: freezing was not
   measured.
6. Delete at once: the logical delete and the background work, for 32.7 MiB and 3.4 GiB.
7. Approach 3: rows and bytes written for one change, in directories of 20 and of 1,000 names, and the hashing time per
   MiB.
8. Memory at 10,000 images: one process with one connection (1 and 3), and one process with up to 10,000 connections
   (2), against 17.7 GiB (0, measured).
9. Whether triggers can keep the rows of a plain SQL writer right in 1 to 3, and with how many rules
   ([#142](https://forge.offworld.nexus/OffworldNexus/flocon/issues/142)).

## Sources

- [Overlayfs, Linux kernel documentation](https://docs.kernel.org/filesystems/overlayfs.html): whiteouts, `index`,
  `xino`, changes to underlying filesystems.
- [SQLite limits](https://www.sqlite.org/limits.html): attached databases.
- [SQLite core functions](https://www.sqlite.org/lang_corefunc.html): no hash is listed.
- [Stacked images with overlayfs](stacked-images.md): the baseline.
- [How it works](../how-it-works.md) and `src/store/schema.rs`: the current model.
