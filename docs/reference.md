# Reference

`flocon` has six commands. `flocon --help` lists them, and `flocon <command> --help` gives a short summary of that command's
options.

## Global options

| Option | Default | Meaning |
| --- | --- | --- |
| `--log-level` | `info` | How much to say: `trace`, `debug`, `info`, `warn` or `error`. Where the messages go is in [where messages go](#where-messages-go). Works before or after the command name. |
| `--log-file` | off | Also append the messages to this file, in any mode. Truncating the file rotates it. A file that cannot be opened stops the command. Works before or after the command name. |
| `-h`, `--help` | | Print help. `flocon --help` lists the commands. `flocon <command> --help`, or `flocon help <command>`, gives a command's options. |
| `-V`, `--version` | | Print the version. Only before the command name: `flocon --version`. After it, the command line is wrong. |

Exit status: `0` on success, `1` when the command fails, `2` when the command line is wrong, such as an option out of range.

## Where messages go

Every message goes to each destination of its process. A line has the time, the level and the text. `error` means that
someone must act, `warn` that something is degraded, `info` covers starts, stops and machines connecting, and `debug` the
internals. Nothing is written per request at `info`.

| How it runs | Destination |
| --- | --- |
| In a terminal | standard error, in colour unless `NO_COLOR` is set |
| Under systemd, as a service | the journal, with each message's priority: `journalctl SYSLOG_IDENTIFIER=flocon`, and `journalctl SYSLOG_IDENTIFIER=flocon -p err` for errors alone |
| `--daemonize` | the journal, or else syslog, under the tag `flocon`. Standard error stays open until the mount is ready, so a start that fails is shown there |
| `--log-file PATH`, in any mode | that file, appended to. In a terminal it also goes to standard error. With `--daemonize` it goes to the system log too |

- A daemon with no system log, which is neither the journal nor syslog, does not start unless `--log-file` is given. It
  says so on standard error, before it goes to the background, so that its messages have a home.
- A log file that cannot be opened stops the command before anything else, and the message names the file.
- A destination that fails is kept, and the next message tries it again. Its failure is written to the others once, as an
  error when it starts: `cannot write to the log file PATH: ...; its messages are lost until it writes again`. When it
  writes again, the others are told once more, at `info`. A destination that fails for one message loses that message.
- A system log that restarted is a new socket. Flocon connects to it again when a message fails, and tries that message
  once more, so the stop line of a daemon reaches a restarted journal or syslog.
- A message longer than one datagram is cut into pieces: 64 KiB for the journal, 8 KiB for syslog, which cuts long lines.
- A panic is written to the same destinations, at `error`, with its thread and its place in the source. Without a
  terminal, a panic that was only printed to standard error would be lost. When another thread is logging, the panic
  waits up to two seconds for it to let go of the lock, and is written before the process aborts. Only a panic under the
  lock, on the thread that holds it, cannot wait: its message goes out with the next message, and is lost if the process
  aborts first.
- Libraries that log through the `log` crate are written too. Their `log.*` fields, which name the paths of the machine
  that built them, are left out.
- Keep a terminal, a system log or a log file where you can read the messages: a message has no destination once all
  of them have failed, and then it is lost.
- To rotate a log file, truncate it in place, for example with `truncate -s 0 PATH`. Flocon does not reopen files, and it
  keeps writing to a file that was moved away, so moving it is no rotation.

## mkfs

```bash
flocon mkfs [OPTIONS] <IMAGE>
```

Creates an image: a new file, with an empty filesystem whose root directory has the given mode and owner. An existing
file that is not empty is refused with `already exists`, and nothing changes.

| Argument or option | Default | Meaning |
| --- | --- | --- |
| `<IMAGE>` | | The file to create. |
| `--mode` | `755` | Permissions of the root directory, in octal, such as `755` or `1777`. Up to `7777`. |
| `--uid` | `0` | Owner of the root directory. |
| `--gid` | `0` | Group of the root directory. |

## mount

```bash
flocon mount [OPTIONS] <IMAGE> <MOUNT_POINT>
```

Mounts the image on `MOUNT_POINT`, which must be an existing directory. The command stays in the foreground, and serves
the files until the filesystem is unmounted.

`mount` and `df` show the image's path as the source of the mount. Every byte that is not an ASCII letter, a digit, `.`, `_`,
`-` or `/` is written as `%XX`, with two uppercase hex digits: a space is `%20`, and `é` is `%C3%A9`. `flocon umount` reads
the same encoding back, so the name in the mount table always finds the image.

To stop it:

- Unmount from another terminal with `flocon umount MOUNT_POINT`, which waits for the stop and says how it ended: see
  [umount](#umount).
- Or send it `SIGINT` (Ctrl+C), `SIGTERM` or `SIGHUP`. The first signal unmounts, and waits for programs that still use
  the files. A second signal stops at once: the image is closed, and programs that still use the files get errors.
- If the unmount fails, the filesystem stays mounted and the command goes on.

The last message says how it ended, in every mode: `stopped cleanly`, or `stop failed` with the reason. A stop that fails keeps the image's changes in `IMAGE-wal`, beside the file the image's name leads to, and the message names that file. With `--daemonize`, read the message in the system log: `journalctl SYSLOG_IDENTIFIER=flocon -p err` shows a failed stop.

| Argument or option | Default | Meaning |
| --- | --- | --- |
| `<IMAGE>` | | The image to mount. It must exist, and no other Flocon process may use it. |
| `<MOUNT_POINT>` | | An existing directory. |
| `--daemonize` | off | Return once the filesystem is mounted, and serve it in the background. Errors before the mount are shown, and the command exits with `1`. Once the mount is ready, the background process writes to the system log, not to the terminal: see [where messages go](#where-messages-go). It refuses to start when there is no system log and no `--log-file`. Not for a systemd service: the unit runs the command in the foreground, see [services](service.md). |
| `--cache` | `48` | Memory for the database pages of the image, in MiB. Values below `4` count as `4`. Half of it is for writes, and half for reads. |
| `--threads` | `4` | Requests handled at the same time, from `1` to `64`. It also sets the number of connections that read the image. |

Mounted by root, the files are visible to every user, according to their permissions. Mounted by anyone else, only that
user sees them, and setuid programs and device files on the mount do not work. Reading a file does not update its access
time.

When `NOTIFY_SOCKET` is set, as systemd sets it for a unit of `Type=notify`, the process that serves the mount sends
`READY=1` to that socket once the filesystem is mounted. It sends nothing when the mount fails. The variable is removed
from the environment at start, so `fusermount3` does not get it.

## umount

```bash
flocon umount <MOUNT_POINT>
```

Unmounts a mount of Flocon, and waits until its image is complete and alone. Use it before copying the image as a backup:
`umount` and `fusermount3 -u` return before Flocon has written its last changes, so they cannot tell whether a copy is
whole.

The command waits until the process that served the image has finished its stop, then checks that no log is left beside
the image. It exits with `0` only then: the image is complete, and no process holds it. A large log takes a while to fold.

Otherwise it exits with `1`, and prints why:

- A program still uses the mount. The mount stays, and Flocon keeps serving it. Close the program, and run the command
  again.
- The stop failed. Flocon left the image without folding its log into it. The message names the log, `IMAGE-wal`, which
  keeps the recent changes, and says not to copy the image without it. Mount the image again, and run `flocon umount`
  once more.
- The log is empty, and still there. A clean stop removes the log, so this is not one. Either another program still has the
  image open, or the stop failed before it logged anything, and the command cannot tell which. The message names the log.
  Close the other programs, and read the messages of the mount. Then mount the image again, and run `flocon umount` once
  more. Do not copy the image while its log is there.
- No Flocon process serves the image: its process was killed, and left the mount behind. The command does not remove
  such a mount. Remove it with `fusermount3 -u MOUNT_POINT`, then mount the image again, and run `flocon umount`.

- The same filesystem is also bound at another place. Its daemon would keep serving it there, so the command refuses it,
  and names that place: unmount it there first.

It works on mounts only. An image served by [`flocon virtiofs`](#virtiofs) is stopped by its own process: see
[backups](durability.md#backups).

A user who mounted an image can unmount it with this command, as with `fusermount3`. Root unmounts directly. It works the
same with or without `--daemonize` and systemd.

## virtiofs

```bash
flocon virtiofs [OPTIONS] <IMAGE> <SOCKET>
```

Serves the image to virtual machines as a virtio-fs device. Flocon creates the Unix socket at `SOCKET`, and waits for the
hypervisor to connect to it. It serves one machine after another. When a machine leaves, Flocon syncs what it wrote, and
waits for the next one.

When `NOTIFY_SOCKET` is set, as systemd sets it for a unit of `Type=notify`, Flocon sends `READY=1` to that socket once
`SOCKET` listens. It sends nothing when the start fails.

Nothing may be at `SOCKET`, or only a socket that no program listens on, such as one left by an earlier run: it is
replaced. A socket that another process listens on is refused, and so is anything else, such as a file, a link or the
image itself. It is left as it is, and the command stops with an error. Put the socket in a directory that only you can
write to, such as `/run/user/$UID`.

A signal (`SIGINT`, `SIGTERM` or `SIGHUP`) stops Flocon. It removes the socket only after a clean stop, once the image is closed.
It removes only the socket it made: when another process has bound `SOCKET` since, that socket is left as it is. After a
failed stop the socket stays where it is, and the last message says so, with the reason and the `IMAGE-wal` file that keeps
the changes (beside the file the image's name leads to). The next `flocon virtiofs` on that path replaces the socket, as it
replaces any socket that no program listens on.

Flocon takes a lock on the path with a file beside the socket, `SOCKET.lock`. It creates that file with mode `0600`, never
removes it, and does not follow a link at its name. Two Flocon processes on one `SOCKET` take turns on this lock. If another
process holds it for more than two seconds, Flocon refuses to start, and the error names the lock file. If it cannot take
the lock when it stops, it leaves the socket in place, prints a warning, and still stops cleanly: the next run replaces the
socket.

Flocon always offers 63 request queues beside the urgent one. The machine's hypervisor sets how many it uses: with
`num-request-queues` in QEMU, from `1` to `63` (see [virtual machines](virtual-machines.md)). Each queue has a thread of
its own, so all 64 threads run while a machine is connected, whatever the number the machine uses.

| Argument or option | Default | Meaning |
| --- | --- | --- |
| `<IMAGE>` | | The image to serve. It must exist, and no other Flocon process may use it. |
| `<SOCKET>` | | The Unix socket that the hypervisor connects to. |
| `--cache` | `48` | Memory for the database pages of the image, in MiB. Same as for `mount`. |
| `--threads` | `4` | Threads of a pool shared by the queues, from `1` to `64`. A queue thread runs one waiting request itself and passes the others to the pool. Requests that sync data (`fsync`, `fsyncdir` and `syncfs`) always go to the pool. It also sets the number of connections that read the image. |

## check

```bash
flocon check [OPTIONS] <IMAGE>
```

Verifies an image: first SQLite's own integrity check, then the directory tree, the data and the extended attributes. It
writes nothing to the image or to its `-wal` file, which it reads as it is. Beside an image that has none, it may create
an empty `-wal` file and a `-shm` file, write-protected ones if the image is write-protected: if you make the image
writable again, do the same for these two files. `mount` and `virtiofs` refuse to start while one of them is
write-protected, and name it.

`check` also refuses an image that is in rollback-journal mode, as `mount`, `virtiofs` and `upgrade` do: it prints that as a
problem, and exits with `1`. See [backups](durability.md#backups).

The image must not be mounted or served: `check` refuses an image that is in use. An image of another format is refused, and
`check` changes nothing in it: see [upgrade](#upgrade). It prints one line per problem on
standard output. With no problem, it prints nothing and exits with `0`. If it finds problems, it exits with `1`, and
prints `N problems in IMAGE` on standard error.

`check` also exits with `1`, with an error on standard error and no count, when it cannot start or finish: the image is missing,
in use, not a Flocon image, or SQLite cannot read it.

| Argument | Meaning |
| --- | --- |
| `<IMAGE>` | The image to verify. |

## upgrade

```bash
flocon upgrade <IMAGE>
```

Brings an image to the current format. It is the only command that changes the format of an existing image: `mount`, `virtiofs` and
`check` refuse an image of another format, and change nothing in it, so that an image never changes under a version that
may still need it. The image must not be mounted or served: `upgrade` refuses an image in use, as `check` does. It refuses an
image in rollback-journal mode too, as `mount` does, before it reports anything: the message gives the `sqlite3` command
that makes it a log image, and [backups](durability.md#backups) says why. So an image that `upgrade` reports as ready is one
that `mount` accepts.

What it does depends on the format of the image:

- **Format 5, the current one:** the command says that the image is already in format 5, and changes no format. No change
  of format exists yet, so no image is upgraded by this version. If a crash left a log beside the image, the command folds
  it into the image when it closes the image, as `mount` does; apart from that fold, it changes no file or attribute.
- **Format 4 or earlier:** refused. This version does not upgrade such an image: use the version that made it.
- **A later format:** refused. The image is for a newer version of Flocon.

This version has no step, so it never upgrades an image. Where a version has a step for an image's format, its upgrade is
one transaction: the image is either as it was, or fully upgraded, and the commit is the moment it is upgraded. A process
that is killed, or a power cut, before the commit leaves the image as it was. After the commit, a power cut may still undo
the upgrade, or lose the recent changes in the image's log, if the directory of the image could not be synced: the command
then says so. If a power cut undid the upgrade, you run the command again. A step cannot commit or roll back: its commit is
refused, and a rollback is refused too, so the image is as it was. See [troubleshooting](troubleshooting.md#upgrade-stops).

In such a version, a row that references nothing is refused before any change is made. The check of the version that reads
the image, `flocon check`, lists that row. No Flocon command repairs it: copy the files to a new image. After the steps, the
upgrade is refused, and the image stays as it was, if a step leaves one of the six triggers of the blocks missing, or
leaves a row that references nothing. Only the names of the triggers are checked: a step that rewrites the body of a
trigger is not refused for it.

The command reports what it did as a message, `upgraded IMAGE from format N to format M` when it upgrades an image, and
`already in format N` when there is nothing to do: see [where messages go](#where-messages-go). It exits with `0` in both
cases, and with `1` when it refuses or fails, with the reason in its message.

| Argument | Meaning |
| --- | --- |
| `<IMAGE>` | The image to upgrade. |
