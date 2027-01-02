# Durability

## What survives

| Event | What you keep |
| --- | --- |
| Flocon is killed, or crashes | Everything that was followed by `fsync` or `sync`, and nearly always all but the last second. |
| The host loses power | Everything that was followed by `fsync` or `sync`. The rest up to some earlier moment. |
| The guest crashes | Everything the guest's kernel had sent. As with any disk, it keeps recent writes in memory for up to 30 seconds. |

In all cases the filesystem is consistent, as it was at one precise moment: no half-done rename, no file with the size of
one version and the data of another. There is nothing to repair.

`fsync` returns once the data is on the disk, provided the disk of the host is honest.

## What happens on errors

If the disk of the host fails, Flocon stops: every operation returns an I/O error from then on. The image should keep its last
consistent state. After a failed flush of the log, or a failed sync of the image, the log is kept under a second name and the
image is refused until that log is recovered: see [after a failed flush](#after-a-failed-flush). When no second name can be
made, the log stays beside the image, and no close of Flocon deletes it. Nothing then refuses a start on the image: see
[what a start still opens](#what-a-start-still-opens), and [after a failed flush](#after-a-failed-flush) too.

### When the disk of the host is full

Flocon keeps 64 MiB of the host's disk free for its log and for deletions. While that room is kept, it refuses new data
with "No space left on device": a write, a truncation or a hole that cuts a block, since the rest of that block is
rewritten. Deleting files, and removing blocks whole, still works. The room is checked when such a change arrives, against
the host's free space. Data still in the open transaction is not on the disk yet, so the host does not count it: once the
room counted for the writes is spent, the open transaction is committed before the host's free space is read again. Its
data is then counted, and a transaction never takes more than the room. Near a full disk, that makes a write commit
the transaction before it.

A program that writes to a file on a full disk sees this:

| Call | What it gets |
| --- | --- |
| `write` | Success. The kernel keeps the data and hands it to Flocon later, so a refusal arrives after the call. |
| `fsync` | `ENOSPC`. Everything written since the last successful `fsync` may be missing from the disk. |
| `close` | Two cases, see below. A `close` is not a durability point: only `fsync` is. |

`close` gets one of two results, depending on what Flocon did with the writes:

- **Refused, never synced:** `close` returns `ENOSPC`. It sends the data that the kernel still holds, Flocon refuses it,
  and the refusal comes back from `close`. This is what `close_reports_a_refused_write` tests.
- **Accepted, then the commit failed:** `close` returns success, and no error reaches the program that wrote. Flocon
  took the data into the open transaction; the commit that would have put it on the disk failed later, when another
  program had taken the room. This is what `close_is_ok_when_the_commit_fails_later` tests.

After a crash and a restart, what the last successful `fsync` covered is kept: all the bytes up to its end are there.
Writes after it are not promised. Flocon decides request by request whether there is room for each one, and commits in
the background, so a later write may be kept in full, in part, or not at all. A large write can be refused while a
smaller one after it is accepted.

The tests show this. Each writes 1 MiB, then 4 KiB further on in the file, when there is only 128 KiB of room for a small
write.

- `refused_write_leaves_the_store_running` writes through `Store`, with fixed sizes, so it is deterministic. The 1 MiB
  write returns `ENOSPC`, and the 4 KiB write after it is accepted and its `sync` succeeds. After a reopen the file has
  its full size, the refused range reads as zeros, and the 4 KiB is intact. A refusal does not stop the store.
- `partial_write_is_reported_by_fsync` runs through the kernel, which holds each write until its `fsync`. Every `write`
  returns success. The kernel chooses the size of its requests, so which `fsync` calls fail is not fixed: the test
  asserts that at least one returns `ENOSPC`. After a clean stop and after a crash, the file holds no more data past the
  synced part than the room held; the rest reads as zeros or as the program's data.
- `partial_write_is_reported_by_close` holds the writes until `close`, which returns `ENOSPC`. After a crash, the same
  bound on the data past the synced part holds.

So a full disk can leave a file at its full size with data missing: zeros are where the refused data should be. A program
that does not check what `fsync` and `close` return does not notice.

Everything that an `fsync` returned for successfully survives a crash of Flocon: it is on the host's disk, and the image
still passes `flocon check`.

If another program fills the host's disk past those 64 MiB, the commit of the open writes fails. Flocon then stops: the
`fsync` that found it returns `ENOSPC`, and so do the later requests to Flocon, such as the lookup of a name, until it is
started again. The kernel may still answer some calls from its cache. The commit that fails can be the one of an `fsync`,
or one that Flocon makes in the background. Free space on the host. This is a failed flush: do not start Flocon on the original,
but recover from a copy of the image and its log, as [after a failed flush](#after-a-failed-flush)
says. Whether anything that an `fsync` returned for successfully is lost is not settled after such a stop. With another program reading the image it can be lost,
and with none the tests do not rule it out either: see
[after a failed flush](#after-a-failed-flush).

The copy of the log into the image can fail for the same reason: it needs room in the image, and a full disk has none. The
copy runs at a clean stop, and in the background once the log holds 64 MiB. A copy that fails for space keeps the log beside
the image, and the log must not be deleted: it holds the synced data that is not in the image yet. It is not a failed flush of
the log, and it keeps no second name: free space, then copy the image and its log as a pair and recover from the copy, as
[after a failed flush](#after-a-failed-flush) says. Starting does not copy the log. The log stays needed until a clean stop has removed it: a background copy
copies it into the image, but does not remove it. `copy_for_space_at_a_clean_stop_keeps_the_log` and
`copy_for_space_in_the_background_keeps_the_log` test this. A copy that fails for space keeps no second name of the log:
a start on the original still opens the image, and the tests check that it does.

Flocon writes its messages to standard error in a terminal, and to the system log with `--daemonize`, where "the filesystem
stops" is an error (see [where messages go](reference.md#where-messages-go)).

These behaviours are tested in `tests/full_disk.rs`, on a 96 MiB tmpfs in a private namespace. Those tests need a user
namespace, a mount and `/dev/fuse`, which the CI job does not get, so `cargo test` lists them as ignored, with the
reason. `tests/conformance/run` runs them with `--ignored`, in its container, against the release binary, and fails if
any of them fails.

After an `fsync` returned an error, the data written since the last successful `fsync` may be lost. Write it again. Calling
`fsync` on the file again, or on a new open of it, may return success: the kernel has already dropped what it could not
write.

### After a failed flush

A flush that fails stops Flocon, as above. The data at risk is in the log beside the image. A commit that an `fsync`
confirmed is in the log, and also in the image once a copy of the log into the image has been synced. The log then holds
the commits that the image lacks. A failed sync of the image, after a copy, is
the dangerous case. SQLite counts the pages of a copy as copied once they are written, before the sync that would make them
durable, and the kernel drops them with the failed sync. The log is then the only copy of those commits, and two things
used to remove it, without any error:

- **The last connection closes.** SQLite deletes the log when no connection is left. Flocon's own connections never fold
  the log, nor delete it, after a failed flush or after a failed sync that SQLite reports, and its background copy stops
  too. A program that reads the image and closes last can still delete the `-wal`: its copy of the log into the image is then
  skipped, as the index says it was made, so the confirmed commits that the image lacks are lost unless the kept name holds
  them. The kept name then holds the log, and the image stays refused. Without a kept name, the log is the only copy.
- **Flocon starts again while another program is still attached.** The index that the two share still says that the copy
  was made. The new start copies only what came after it, and the next change starts the log over.
- **Flocon starts again after a failed flush of the log.** The kernel dropped the pages of the log that the flush could not
  write, but a read of the log can still return them from its cache, until the kernel lets go of them. A start appends
  after what the log holds, and its own sync succeeds without writing those pages again. A later power cut can then lose
  commits that the new run confirmed. So a start after a failed flush is refused, as [after a failed flush](#after-a-failed-flush)
  says, while the log is kept under its second name.

So when a flush of the log fails, or a sync of the image fails, Flocon keeps the log under a second name, `IMAGE-wal.failed`, beside the image. That name
is a hard link to the same file as the `-wal`, so it costs no room and works on a full disk. The two names then share one
file: a program that writes the image, or that restarts or truncates the log, changes both, and the kept name is no
snapshot. On a file system without hard links the log is copied instead, to `IMAGE-wal.failed.partial`, which is renamed to
`IMAGE-wal.failed` only once the copy is whole. A kill, a power cut or a failed copy in between leaves the partial copy, and
Flocon then refuses the image while it exists. A death before the link or the copy is made keeps nothing: the `-wal` beside
the image is then the only copy.

A failure that keeps no second name, or keeps one whose directory entry is not synced, does not remove the log either. That
is a failed sync of the image where no link and no copy of the log can be made, or a failed sync of the directory after the
name was made. After a failed flush of the log, or a failed sync that SQLite reports, the connections of the stopped store are
always told not to fold the log into the image or to delete it when they close, whether or not a name was made. So the
`-wal` beside the image stays, and it is the log to recover from. A start refuses the image only while the kept name or a partial copy exists. Without either, a
start opens the image and replays the `-wal`. With another program still attached, that can lose data, as described above,
so the steps below say not to start on the original. [What a start still opens](#what-a-start-still-opens) lists the cases.

While the kept name exists, `mount`, `virtiofs` and `check` refuse the image, and `umount` does not report it complete, even
when the `-wal` has been deleted. The same holds while a partial copy exists. Each refusal names the file to recover from.
Nothing opens the kept name as a log, so Flocon never replays it over newer data. It is used only when you recover from a
copy, as below.

The kept name is made for a failed `fsync` that Flocon makes itself on the log: a flush at a commit, a sync, a stop, or the
first sync of a start. It is also made for a failed sync that SQLite reports from a commit or a checkpoint
(`SQLITE_IOERR_FSYNC`): the copy of the log into the image, and a sync of the log that SQLite runs itself inside such a commit
or checkpoint. SQLite does not say which file failed, so a failed sync of the log inside a commit is treated as a failed sync of
the image, not as a failed flush. Either way Flocon's connections never fold or delete the log afterwards, as in the first
bullet above. Nothing removes the kept name: it stays until someone recovers from a copy, and while it exists the image is
refused. It is not made for a stop that only waits for a reader still using the log (that is not a failure: see
[backups](#backups)), or for a copy that fails for space (see
[when the disk of the host is full](#when-the-disk-of-the-host-is-full)). A failure that another program sees first, such as a
failed sync of its own copy of the image, is not seen by Flocon, so nothing is kept for it.

### What the kept log holds after a failed flush

After a failed flush of the log, the kept name holds the log as the failure left it: it is the same file as the `-wal`,
or a copy of it where no link can be made. Every commit that an `fsync` returned for successfully is on the disk: in the log,
or in the image where a copy had already moved it. A later flush that fails does not undo an earlier success, so the kept
name holds every confirmed commit that the image lacks. Nothing after that success was confirmed. The commits of
the failed flush, and any written after it, are in the log in full, in part, or not at all. The kernel may still return
the pages that could not be written from its cache, so a read or a copy can show them, but they are not on the disk.

Recovery replays the log only as far as its last whole commit. So the copy holds every confirmed commit, and it may also
hold commits whose `fsync` returned an error, which were never confirmed: write those again. Following the steps below
loses no confirmed commit, provided one of the two names holds the log. Where neither does, nothing is kept: see
[what a start still opens](#what-a-start-still-opens).

The tests show this. `a_start_after_a_failed_flush_of_the_log_is_refused_and_keeps_the_confirmed_commit` makes a flush fail
after an earlier one succeeded, refuses the next start, and reads the confirmed file back from a copy of the pair.

### What a start still opens

A start refuses the image only while the kept name or a partial copy exists. These cases still open it:

- **No failure.** A crash or a kill, with neither a failed flush nor a failed sync of the image, leaves a `-wal` that
  replays as it always has: a torn frame is not replayed.
- **A stop that waited for a reader.** The log was flushed, and it is not a failure: a start replays it, and the next clean
  stop folds it into the image.
- **A copy that failed for space at a clean stop.** Nothing was kept, and the log is whole beside the image; the tests
  `copy_for_space_at_a_clean_stop_keeps_the_log` and `copy_for_space_in_the_background_keeps_the_log` check this.
- **A failed flush, or a failed sync of the image, where no second name could be made.** A link is refused and a copy
  cannot be made, for instance because a full disk has no room for a new name. Nothing was kept, so nothing refuses the
  start, and the start replays the `-wal`, then appends after it. This is the case the refusal cannot cover. The `-wal`
  beside the image is then the only copy of the log: do not start on the original. Copy the image and its `-wal` as a pair,
  and recover from the copy, as the steps below say.
- **A death, or a power cut, before the kept name is on disk.** The flush had failed, but the process was killed, crashed,
  or lost power before the name was made, so nothing refuses the start, and it replays the `-wal`. A link is made at once,
  while the failed flush holds the lock on its sync, so this window is short. A copy, where no link can be made, takes
  longer: a death during it leaves the partial copy, which refuses the image, and a death before it leaves neither name.
  A power cut can also lose a link whose directory entry was not yet synced: see the directory bullet below. Then the
  `-wal` beside the image is the only copy of the log: do not start on the original.
- **A failed sync of the directory after the kept name was made.** The name may not survive a power cut. While it exists, the
  start is refused. If a power cut lost it, the start replays the `-wal`, which was kept beside the image too: do not start
  on it before the steps below are done.
- **A sync that fails in another program.** Flocon does not see it, so nothing is kept for it: see above.

The tests in `src/store/mod.rs` reproduce the cases on a simulated disk, where a failed sync of the image puts back the
image as it was before the copy. `a_reader_that_closes_last_after_a_failed_image_sync_keeps_the_confirmed_commit` and
`a_restart_beside_a_reader_after_a_failed_image_sync_is_refused_and_keeps_the_log` check that the kept log holds the
confirmed data, and that the image is refused. `a_stop_after_a_failed_image_sync_with_no_reader_keeps_the_confirmed_commit`
is the case with no reader at all. `a_reader_that_closes_last_keeps_a_confirmed_commit_when_the_image_sync_succeeds` is the
control: the same reader loses nothing when the sync works. `a_log_without_hard_links_is_copied_whole_and_recovers_the_confirmed_commit`
and `an_interrupted_copy_of_the_log_keeps_the_image_refused_and_the_log_beside_it` cover the copy path.
`a_failed_flush_of_the_log_is_kept_and_not_folded_by_the_last_close`, `a_failed_flush_whose_log_cannot_be_kept_is_not_deleted_by_the_last_close`,
`a_failed_image_sync_whose_log_cannot_be_kept_is_not_deleted_by_the_last_close` and `a_failed_directory_sync_after_the_kept_name_keeps_the_log_beside_the_image`
check that the log stays beside the image when no second name holds it. `a_start_whose_log_sync_fails_keeps_the_log_and_refuses_the_next_start`
checks the first sync of a start the same way. `umount_does_not_call_an_image_complete_while_a_copy_of_its_log_is_interrupted` in
`tests/full_disk.rs` checks that `flocon umount` refuses the image while a partial copy exists. These tests show the data
kept; they do not show that a recovery from a copy is right, which the steps below have to make sure of.

What to do after a failed flush. A flush failed when the messages show an error from the disk, `No space left on device` from
a commit, or a copy into the image that failed. If you cannot tell, treat it as failed. A stop whose only reason is a reader
still using the log is not a failed flush. A flush that fails during a clean stop (`stop failed` in the messages) makes the
process exit at once, so step 1 comes first, then:

1. Copy the image and its log as a pair to another place, and keep the originals. Do it as soon as the flush fails. Reads
   of the files can come from the kernel's cache, which holds the pages that could not be written, for a while. A Flocon that
   keeps serving errors stays up until it is unmounted, but copy before anything else anyway. Through a symbolic link, the
   log is beside the file the link leads to. Which file is the log:
   - If `IMAGE-wal.failed` exists, it is the log of the failure. It is the same file as `IMAGE-wal` while the two names share
     one file. Once another program has reopened the image, `IMAGE-wal` may be another file with other frames, so do not take
     the two for identical. Copy the kept name as the copy's log: `cp IMAGE new-a` and `cp IMAGE-wal.failed new-a-wal`. The
     name on the right is what matters: the copy's log must be named `new-a-wal`, not `new-a-wal.failed`.
   - If only `IMAGE-wal` exists, which is what a failure that kept no second name leaves, copy it the same way:
     `cp IMAGE new-a` and `cp IMAGE-wal new-a-wal`.
   - If `IMAGE-wal.failed.partial` exists, it is an incomplete copy: do not use it as the log. If `IMAGE-wal` also exists,
     that is the complete log, and it is the one to copy. If neither name exists, no whole copy of the log is kept: the
     confirmed commits after the image's last complete copy are then lost, and the copy can only be the image alone.
   The copy keeps the log, and with it the confirmed data. Run `sync` after the copy: a copy that is not on the disk can be
   lost in a power cut, and the originals are then the only copy. Following these steps loses nothing that a flush confirmed,
   as long as one of the two names holds the log and the disk of the host does what `fsync` reports: see
   [what the kept log holds](#what-the-kept-log-holds-after-a-failed-flush).
2. Close every other program that reads the image, and do not open the image with one until step 1 is done. Do not write to the
   image, and do not restart or truncate its log, with any program: a write to the image, or a checkpoint that restarts or
   truncates the log, changes the kept name too, since the two names share one file.
3. Recover from the copy, not from the original. Free the space or repair the disk, then start Flocon on the copy, on a
   healthy disk, with nothing else attached, and stop it cleanly (see [backups](#backups)): the clean stop copies the whole
   log into the copy and removes the log. Do not start Flocon on the original, and do not open it with any program, until
   the files have been read back from the copy.
4. Check the copy with `flocon check`, then mount the copy and read the files you need back from it. `check` does not compare
   contents, and a clean check does not prove that the data is there. Keep the copy, and the original, until the files have
   been read back.
5. Before you put the recovered copy back under the image's name, or make a new image there, move the original image away
   with its `-wal`, `-shm`, `-wal.failed` and `-wal.failed.partial` files, if they exist. The kept name belongs only to the image
   that was there at the failure: a new image with it is refused, and the old log must not be replayed over it.

## Backups

For an image that is mounted, unmount with `flocon umount MOUNT_POINT`, then copy the image. The command returns 0 only once
the image is complete and no process holds it. `umount` and `fusermount3 -u` return before Flocon has finished writing, so
they cannot tell you that. Any user who mounted can run it, with or without `--daemonize` and systemd.

An image served by `flocon virtiofs` has no mount, so `flocon umount` does not apply. Stop that process with Ctrl+C or
`SIGTERM`, and wait for it to exit. Its last line says `stopped cleanly`, or `stop failed` with the reason and the name of
the log. Copy the image only after `stopped cleanly`, and only when no log is beside it: a `stop failed`
leaves the log with the recent changes, and the image is then not whole.

While a mount runs, or after a crash, recent changes are in a second file next to the image,
which ends in `-wal`. Through a symbolic link, it is beside the file the link leads to, not beside the link. The two go together: **never copy or move one without the other, and never delete it.** After a
clean stop there is only the image. A stop that cannot copy the whole log into the image, because a reader still uses the log for about 20 seconds (a read of
the store, or another program that reads the image), fails with an error. The store then refuses every change, and the
log, with its commits flushed, stays beside the image: nothing is lost. `flocon umount` fails too, and says why: it names that log, and the image must not
be copied without it. If a flush failed, stop here and follow [after a failed flush](#after-a-failed-flush):
do not mount the original again. Otherwise, close the other programs that read the image, mount it again, and run `flocon umount`
once more: the stop folds the log into the image.

An image with a second hard link, under another name, is refused: each name would keep its own `-wal`. See
[the image is refused](troubleshooting.md#the-image-is-refused). An image whose flush or sync failed is refused too, while its kept log
`IMAGE-wal.failed` exists: see [after a failed flush](#after-a-failed-flush) and
[a failed flush or sync kept its log](troubleshooting.md#a-failed-flush-or-sync-kept-its-log). `flocon umount` fails in the same
case, and names that file.

To back up without stopping, let SQLite do it. It sees everything up to the last second:

```bash
sqlite3 disk.flocon "vacuum into 'backup.flocon'"
sqlite3 backup.flocon "pragma journal_mode = wal"
```

`vacuum into` writes its copy in rollback-journal mode, whatever the image was, and `mount` and `virtiofs` refuse an image in
that mode. The reason is the log: `fsync` flushes only the `-wal`, so it confirms a commit only in WAL mode. In rollback mode SQLite
makes a commit durable itself, but at `synchronous = normal` it does not sync the directory when it removes the journal. After a
power cut the journal can come back and roll back a commit that `fsync` had confirmed. So run the second command before the copy is
mounted. Then the copy is a log image, like the original, and it opens.

Any image not made by `flocon mkfs` can be in rollback mode, for example one that another SQLite tool wrote: the same command
makes it a log image. `flocon check` reports an image in rollback mode as a problem, as `mount` refuses it, so a check that
passes means that the image is not in rollback mode.

A copy made with the instructions of 0.2.0 is image format 2. This version reads only format 5, so it cannot read such a copy.
0.2.0 reads it, but sets WAL only when it creates an image: run the second command on the copy before mounting it with 0.2.0.
To use the data in this version, make a new image and copy the files into it.

!!! warning "Not on a network share"

    SQLite needs working locks and shared memory. Keep running images on a local disk.
