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

When the disk of the host is almost full, writes are refused with "No space left on device" while 64 MiB remain. Deleting
files still works.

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
