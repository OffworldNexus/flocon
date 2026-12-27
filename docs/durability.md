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

The tests `partial_write_is_reported_by_fsync` and `partial_write_is_reported_by_close` show this. In both, a large write
is refused and a 4 KiB write after it is accepted by the kernel, then:

- `fsync` returns `ENOSPC`. A `close` after it may return `ENOSPC` again or success, since `fsync` has already reported the
  error. Nothing is reported silently.
- `close` without `fsync` returns `ENOSPC`.
- After a crash, the file holds only the synced part. After a clean stop, it holds the synced part and a prefix of the
  pieces Flocon accepted: shorter than what the program wrote.

The "full size with data missing" of a program that did not `fsync` is therefore possible in another form: a later piece
accepted after a refused one leaves zeros where the refused data should be, at the full size. The tests do not reproduce
that case, since the kernel decides the order and size of the requests. What `fsync` covered is kept in every case.

Everything that an `fsync` returned for successfully survives a crash of Flocon: it is on the host's disk, and the image
still passes `flocon check`.

If another program fills the host's disk past those 64 MiB, the commit of the open writes fails. Flocon then stops: the
`fsync` that found it returns `ENOSPC`, and every later operation, reads included, returns `ENOSPC` as well, until Flocon
is started again. A failed commit is found by the next `fsync`, by a lookup, or by Flocon's own background commit,
whichever comes first. Free space on the host, then start Flocon again. Nothing that an `fsync` returned for successfully
is lost.

Flocon writes its messages to standard error. With `--daemonize` that is `/dev/null`, so the "the filesystem stops" message
is lost: start `flocon mount` without `--daemonize` to see it.

These behaviours are tested in `tests/full_disk.rs`, on a 96 MiB tmpfs in a private namespace. Those tests need a user
namespace, a mount and `/dev/fuse`, which the CI job does not get, so `cargo test` lists them as ignored, with the
reason. `tests/conformance/run` runs them with `--ignored`, in its container, against the release binary, and fails if
any of them fails.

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
