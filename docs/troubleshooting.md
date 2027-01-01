# Troubleshooting

Flocon writes each message after the time and the level, as in `2026-01-01T12:00:00.000000Z ERROR disk.flocon is already in
use`. This page leaves the time and the level out. `IMAGE` and `MOUNT_POINT` stand for your paths. Where the messages go
depends on how Flocon runs: see [where messages go](reference.md#where-messages-go).

With `--daemonize`, the messages after the mount go to the system log: `journalctl SYSLOG_IDENTIFIER=flocon`, with
`-p err` for errors alone. With `--log-file`, they are also in that file.

## Mounting fails

### `fuse session failure: open /dev/fuse: No such file or directory (os error 2)`

The system has no FUSE device. On a host, load the driver with `sudo modprobe fuse`. A container must be given the
device, for instance with `docker run --device /dev/fuse`.

### `cannot mount without the program fusermount3, which is not installed or not in PATH: install the package fuse3 of your distribution`

The program `fusermount3` is not installed, or is not in your `PATH`. Flocon needs it to mount when it is not allowed to
mount by itself, for instance when you are not root. Install the package `fuse3` of your distribution.

### `fuse session failure: Unexpected exit code when running fusermount: Some(1)`

`fusermount3` could not mount. The line it prints just above says why, for instance
`fusermount3: mount failed: Operation not permitted` in a container that is not allowed to mount.

### `fuse session failure: failed to mount "MOUNT_POINT": EACCES: Permission denied`

The system forbids the mount, even to root. In a Docker container, this is what AppArmor does.

To mount in a Docker container, give it the device, the right to mount, and no AppArmor profile. With `SYS_ADMIN` and
without AppArmor, root in the container may be able to take over the host, so do this only for software you trust:

```bash
docker run --device /dev/fuse --cap-add SYS_ADMIN --security-opt apparmor=unconfined ...
```

### `fuse session failure: invalid mountpoint "MOUNT_POINT"`

The mount point does not exist, or cannot be reached. Create it with `mkdir`.

### `fuse session failure: "MOUNT_POINT" is not a directory`

Either the mount point is a file, or it is what remains of a mount whose Flocon process is gone: see
[Transport endpoint is not connected](#transport-endpoint-is-not-connected).

### `serving: can't open the fusectl abort file (...), so a stop leaves the connection of a busy mount up`

This is a note, at the level `INFO`, and not a failure. It is usual when Flocon is not run by root, and in containers.
The mount works, and there is nothing to do.

## The image is refused

### `cannot open IMAGE: No such file or directory (os error 2)`

There is no file at that path: check it.

### `cannot open IMAGE: Permission denied (os error 13)`

`mount` and `virtiofs` need to read and write the image, and `check` to read it. An image made with `sudo flocon mkfs`
belongs to root.

### `cannot open IMAGE: ...: its directory is not writable, and SQLite must create the -wal and -shm files beside the image`

The image may be fine. Flocon creates files next to it, so you must be allowed to write in its directory.

### `database: unable to open database file: IMAGE`

`mkfs` could not create the file. Its directory must exist, and you must be allowed to write in it.

### `database: attempt to write a readonly database`

The image, or its `-wal` or `-shm` file, is write-protected. `check` creates those two write-protected beside a
write-protected image, and they stay that way when you make the image writable. Give yourself the permission to write all
three. Until you do, `mount` and `virtiofs` refuse to start, with `IMAGE-wal is write-protected` or `IMAGE-shm is
write-protected`: they do not start and fail on the first write.

### `IMAGE already exists`

`mkfs` does not overwrite a file that is not empty. Choose another name.

### `IMAGE is already in use`

Another Flocon process is mounting, serving, checking or upgrading this image. `pgrep -a flocon` lists them. Unmount or stop that
one. There is no lock file to delete: the image is free as soon as the process is gone.

### `IMAGE has N hard links. Each name keeps its own -wal file, so opening the image under one name can miss the changes a crash left under another name, and lose them. ...`

`N` is the number of names. Flocon refuses such an image, in `mount`, `virtiofs`, `check` and `upgrade` alike. The image itself is not
damaged. Each name has its own `-wal` file beside it, and the recent changes are in the `-wal` of the name the image was
last opened under. Opened under another name, the image does not see them.

Do not remove a name to fix this: its `-wal` may hold the only copy of recent changes. Work on copies instead. Make the
copies while no Flocon process uses the image (see [backups](durability.md#backups)).

1. Find every name. A name can start differently, and can be in any directory on the same disk. `df --output=target IMAGE`
   prints the mount point of that disk, then `find MOUNT_POINT -xdev -samefile IMAGE` lists the names. Find all `N` before
   you go on: if fewer are listed, some are in directories you cannot read. Find them, as root if needed.
2. For each name, look at its `-wal`: `ls -l NAME-wal`. A missing file, or one of 0 bytes, holds no recent change.
3. For each name with a non-empty `-wal`, copy the image and that log under new names, one pair per log:
   `cp IMAGE new-a` and `cp NAME-wal new-a-wal`. A copy is a new file, not another name of the image. If no name has a
   non-empty `-wal`, there is no recent change to keep: copy the image alone, `cp IMAGE new-a`, with no log, and use that
   copy.
4. Check each copy: `flocon check new-a`. A copy that checks clean is sound. Check cannot tell which copy is the newest.
5. Choose the copy to use:
   - **A `-wal` is out of date** if the image was used under another name after that `-wal` was last written. Some of
     its changes may exist only in that log, and replaying it could put old data over newer data and corrupt the image.
     What only it holds cannot be merged back safely. Do not use it. Copy the image alone (`cp IMAGE new-b`, with no
     `-wal`) and check that copy instead.
   - **Several non-empty `-wal` files** give several copies. If more than one copy checks clean and they hold different
     data, keep all the copies and all the originals, and decide with someone who knows what the data should be.
6. Leave the originals and every `-wal` where they are until you have verified the copy you use. Mount or check that copy
   under its own name.
7. Only when the copy is in use and you no longer need the originals, you may remove the names you do not keep, with `rm`,
   but never a `-wal` that is not empty. Do not remove a name in a backup tree: a backup made with hard links, such as
   `rsync --link-dest` makes, shares the image, and removing a name there deletes that file from the backup. Leave those
   names as they are.

### `IMAGE is not in WAL mode (its journal_mode is delete). Flocon opens only images in WAL mode: ...`

The image is in rollback-journal mode. `flocon mkfs` makes images in WAL mode, but a copy made by `vacuum into`, or by any other
SQLite tool, may not be. Make it a log image, while no Flocon process uses it: run the `sqlite3` command the message gives, which
sets `pragma journal_mode = wal`. The data is kept; then try again. `mount`, `virtiofs` and `upgrade` give this refusal alike, and
`check` gives the same message as a problem, and exits with `1`. The [backups](durability.md#backups) section says why.

A copy made with the instructions of 0.2.0 is image format 2, which this version does not read. Use 0.2.0 for it, as that
section says.

### `IMAGE is not a Flocon image`

The file is something else: check the path. An empty file or another SQLite database gets this message too, and so can a
damaged image. A full or failing disk may also end here: rule that out before you give up on the file.

### `IMAGE has format 4, older than format 5: this version of Flocon does not read it, and cannot upgrade it. Use the version that made it`

The image was made by a version of Flocon with an older format. The numbers tell which. This version does not upgrade
it: use the version that made the image, and copy its files to a new image with that version.

### `IMAGE has format 6, newer than the format 5 that this version of Flocon reads: use a newer version of Flocon`

The image was made by a newer version of Flocon. The first number is the format of the image, the second the format of the
version you run. Use a newer version that reads the image's format.

### `` IMAGE has format 5, which this version does not read yet: upgrade it first with `flocon upgrade 'IMAGE'` ``

A version of Flocon whose format is newer than the image's prints this, for an image of an earlier format that it can
upgrade. Run `flocon upgrade` with that version, as the message says: it changes the image to the format of that version.
This version reads format 5 and has no change of format yet, so it never prints this message. See
[upgrade](reference.md#upgrade).

### `IMAGE has no triggers for its blocks, so it was made before they existed: this version does not read it, and does not upgrade it`

A format 5 image made before the triggers of its blocks existed has none, and nothing keeps its bytes right. This version
does not read it and does not upgrade it. Copy its files with the version that made it, to a new image.

### `IMAGE was made by Flocon 0.1, whose format is no longer supported: ...`

As the rest of the message says: mount it with that version and copy the files to a new image.

## `virtiofs` does not start

### `another process listens on SOCKET, so it is not replaced`

A program, often another `flocon virtiofs`, already serves on this socket. Stop it, or give another path.

### `SOCKET exists and is not a socket, so it is not replaced`

Something else is at the path given for the socket: a file, a directory, a link, or the image itself if the two arguments
are swapped. It is left as it is. Give a path where there is nothing, such as `/run/user/$UID/flocon.sock`.

## While mounted

### `Transport endpoint is not connected`

The Flocon process that served this mount was killed, or crashed. Every program that uses the mount point gets this
error. Remove the dead mount, then mount again:

```bash
fusermount3 -u MOUNT_POINT
flocon mount IMAGE MOUNT_POINT
```

See [what survives](durability.md#what-survives) such a stop. Keep the file ending in `-wal` next to the image: it holds
recent changes.

### `No space left on device`

The disk of the host, the one that holds the image, is almost full. Flocon refuses new data while 64 MiB remain, to
keep the image safe. Free some space on that disk. Deleting files still works, unless Flocon has stopped (see below).

A `write` may succeed all the same: the error then comes from `fsync`, or from `close`. A `close` that succeeds proves
nothing. Data written since the last successful `fsync` may be lost, and only writing it again saves it: another
`fsync` may succeed although the data was dropped. What an `fsync` returned success for is kept.

If another program fills the disk past those 64 MiB, Flocon may stop, and prints `the filesystem stops after an error on
IMAGE: ...` (with `--daemonize`, it is in the system log, as an error). From then on every operation, reads and deletions included, fails with
`No space left on device`. Free space on the host, then restart Flocon: unmount and mount again, or stop
`flocon virtiofs` and start it again.

### `Input/output error`

If Flocon also printed `the filesystem stops after an error on IMAGE: ...`, its database failed, for instance because of
a damaged image or a failing disk. From then on every operation gets this error. The image keeps its last consistent
state. If the disk of the host was full, the error is [`No space left on device`](#no-space-left-on-device) instead.

1. Unmount with `fusermount3 -u MOUNT_POINT`, or stop `flocon virtiofs`.
2. Look at the health of the disk of the host.
3. Copy the image to a healthy disk, together with its `-wal` file if there is one.
4. [Check the copy](#check-reports-problems). `check` writes nothing to an image, but the original stays safe from
   whatever you try next.

### `fusermount3: failed to unmount MOUNT_POINT: Device or resource busy`

A program still has a file open on the mount, or has its current directory there. `fuser -vm MOUNT_POINT` shows which.
Close it, then unmount again.

### `the unmount failed: MOUNT_POINT could not be unmounted`

`flocon umount` could not unmount: a program still has a file open on the mount. Nothing was stopped, and Flocon keeps
serving the image. Close the program, then run `flocon umount MOUNT_POINT` again. See [umount](reference.md#umount).

### `the stop failed: Flocon stopped without folding its log into IMAGE`

`flocon umount` unmounted, but the image is not complete: its log, `IMAGE-wal`, holds changes that are not in the image
yet. Do not copy the image without that log. The reason is in the messages of the mount, with `--log-file` or in the
system log, as `stop failed`. Most often it is `a reader still uses it`: a program read the image while Flocon stopped.
Mount the image again, close the readers, and run `flocon umount` again: the stop folds the log into the image.

### `no process serves IMAGE, so MOUNT_POINT is not a mount of it`

The Flocon process that served the image was killed, or crashed, so its mount is dead. `flocon umount` does not remove it:
do that with `fusermount3 -u MOUNT_POINT`. Then, if `IMAGE-wal` exists, mount the image again and run `flocon umount`:
that folds the log into the image.

### `MOUNT_POINT is also mounted at OTHER`

The same filesystem is bound at two places, for instance with `mount --bind`. Unmounting one leaves Flocon serving the other,
so `flocon umount` refuses to wait for a stop that would not come. Unmount `OTHER` first, then run `flocon umount MOUNT_POINT`.

### Ctrl+C prints `unmounting`, and Flocon does not stop

The mount is hidden, and Flocon waits for the programs that still use its files. A second Ctrl+C stops at once, with
`stopping without waiting for the programs that use the files`: those programs get errors.

### Another user gets `Permission denied` on the mount

A mount made by a user who is not root is visible to that user only, so not even to `sudo`. To share the files with
other users, mount as root: the permissions of the files then apply. Do this only with an image you trust, as setuid
programs and device files in it then work, and can give control of the host.

## `check` reports problems

`flocon check` prints one line per problem, then their count. For example:

```text
inode 1 has 5 links, not 2
1 problems in IMAGE
```

It can also fail with `database: database disk image is malformed`, which means that SQLite itself cannot read the
image. `mount` may then fail with the same message.

Flocon has no command that repairs an image. Stop Flocon first, and keep the original untouched: `check` writes nothing
to it, but `mount` does. Copy the image and its `-wal` file, if there is one, together to a healthy disk, and run
`check` or recover files only on that copy. Then restore a [backup](durability.md#backups), or copy the files that can
still be read from the mounted copy to a new image.

A damaged image that a failing disk or a badly made copy does not explain is a bug:
[report it](https://forge.offworld.nexus/OffworldNexus/flocon/issues).

## `upgrade` stops

This version of Flocon prints none of the messages below. It has no step for any format, so its `flocon upgrade` never
changes an image's format: it only reports that an image is already in format 5, and refuses the other formats. If a crash
left a log beside a format 5 image, it folds the log into the image as `mount` does: apart from that fold, it changes no file
or attribute. A format 5 image that is not in WAL mode is refused before anything else, with the message of [The image is
refused](#the-image-is-refused), and it stays as it was: `mount` refuses it too. The messages that this version does print
are under that section, and in [upgrade](reference.md#upgrade).

Each message below needs a step, so it appears only in a later version that has one. A step runs in one transaction, and
these messages come from that transaction, or from the directory sync after its commit. The reason is the part after the
colon. In the headings, N is the format that the upgrade makes. F is the format that the image had before the upgrade: an
upgrade that fails before its commit leaves the image in F, and the version that reads format F checks it with
`flocon check`.

### `IMAGE: the upgrade to format N failed, and the image is unchanged: ...`

The image is as it was, in format F. The reason is one of these: a step failed; a step tried to commit, or rolled back the
transaction, and the upgrade refused it; the steps would leave the image without the triggers of its blocks, or with a row
that references nothing; or the database failed before the commit, on a full or failing disk, or on a damaged image. Running `flocon upgrade 'IMAGE'` again
gives the same result until the cause is gone. A step is part of the version that runs it, so if a step is at fault,
report it.

### `IMAGE: the upgrade to format N failed, and the image is unchanged: the image already has a row of table T that references nothing`

The image was damaged before the upgrade, and it is still in format F. The upgrade does not repair it, and no Flocon
command does. `flocon check` with the version that reads format F prints the table and the row. The image stays refused
until the row is gone, and the remedy is to copy the files to a new image with that version.

### `IMAGE: the commit of the upgrade to format N failed (...): the image is upgraded only if the commit reached the disk. Run flocon upgrade 'IMAGE' again: ...`

The commit failed, for example on a full disk. Whether the change reached the disk is not known from here. Run
`flocon upgrade 'IMAGE'` again: it reports the format the image has, or upgrades it if the commit did not reach the disk.

### `IMAGE is committed, in format N, but its directory DIR could not be synced (...)`

The upgrade is committed, and the image is in format N. Until the directory is synced, a power cut may still undo the
upgrade, or lose the recent changes in the image's log. Running `flocon upgrade 'IMAGE'` does not sync the directory: when
the image is already in format N, it only says so, and folds a leftover log into the image, as `mount` does. If a power cut
did undo the upgrade, the image is in format F again, and the same command upgrades it to format N.

## Recent files are missing from a copied image

While Flocon runs, or after a crash, recent changes are in a second file next to the image, which ends in `-wal`. A copy
of the image alone does not have them. Go back to the original, and follow [Backups](durability.md#backups).
