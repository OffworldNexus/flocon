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

If the disk of the host fails, Flocon stops: every operation returns an I/O error from then on. The image keeps its last
consistent state.

### When the disk of the host is full

Flocon keeps 64 MiB of the host's disk free for its log and for deletions. While that room is kept, it refuses new data
with "No space left on device", and deleting files still works. The room is checked when a write arrives. Data still in
the open transaction is not on the disk yet, and is not counted: it is committed within a second or after 12 MiB, and
may then take part of that room.

A program that writes to a file on a full disk sees this:

| Call | What it gets |
| --- | --- |
| `write` | Success. The kernel keeps the data and hands it to Flocon later, so a refusal arrives after the call. |
| `fsync` | `ENOSPC`. Everything written since the last successful `fsync` may be missing from the disk. |
| `close` | Success, even after writes that were never synced. A `close` is not a durability point: only `fsync` is. |

Everything that an `fsync` returned for successfully survives a crash of Flocon: it is on the host's disk, and the image
still passes `flocon check`.

If another program fills the host's disk past those 64 MiB, the commit of the open writes fails. Flocon then stops: the
`fsync` that found it returns `ENOSPC`, and every later operation, reads included, returns `ENOSPC` as well, until Flocon
is started again. (A failed commit is found by the next `fsync` or by Flocon's own background commit, whichever comes
first.) Free space on the host, then start Flocon again. Nothing that an `fsync` returned for successfully is
lost.

After an `fsync` returned an error, the data written since the last successful `fsync` is lost. Write it again. Calling
`fsync` on the file again, or on a new open of it, may return success: the kernel has already dropped what it could not
write.

## Backups

Stop Flocon and copy the image. While it runs, or after a crash, recent changes are in a second file next to the image,
which ends in `-wal`. The two go together: **never copy or move one without the other, and never delete it.** After a
clean stop there is only the image.

To back up without stopping, let SQLite do it. It sees everything up to the last second:

```bash
sqlite3 disk.flocon "vacuum into 'backup.flocon'"
```

!!! warning "Not on a network share"

    SQLite needs working locks and shared memory. Keep running images on a local disk.
