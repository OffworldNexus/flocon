# Reference

`flocon` has four commands. `flocon --help` lists them, and `flocon <command> --help` gives a short summary of that command's
options.

## Global options

| Option | Default | Meaning |
| --- | --- | --- |
| `--log-level` | `info` | How much to say: `trace`, `debug`, `info`, `warn` or `error`. Messages go to standard error, in colour only when that is a terminal. Works before or after the command name. |
| `-h`, `--help` | | Print help. `flocon --help` lists the commands. `flocon <command> --help`, or `flocon help <command>`, gives a command's options. |
| `-V`, `--version` | | Print the version. Only before the command name: `flocon --version`. After it, the command line is wrong. |

Exit status: `0` on success, `1` when the command fails, `2` when the command line is wrong, such as an option out of range.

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

To stop it:

- Unmount from another terminal with `fusermount3 -u MOUNT_POINT`.
- Or send it `SIGINT` (Ctrl+C), `SIGTERM` or `SIGHUP`. The first signal unmounts, and waits for programs that still use
  the files. A second signal stops at once: the image is closed, and programs that still use the files get errors.
- If the unmount fails, the filesystem stays mounted and the command goes on.

In the foreground, the last message on standard error says how it ended: `stopped cleanly`, or `stop failed` with the reason. A stop that fails keeps the image's changes in `IMAGE-wal`, beside the file the image's name leads to, and the message names that file.

| Argument or option | Default | Meaning |
| --- | --- | --- |
| `<IMAGE>` | | The image to mount. It must exist, and no other Flocon process may use it. |
| `<MOUNT_POINT>` | | An existing directory. |
| `--daemonize` | off | Return once the filesystem is mounted, and serve it in the background. Errors before the mount are shown, and the command exits with `1`. Once the mount is ready, the background process writes nothing to the terminal, so later messages, such as the unmount, are lost. |
| `--cache` | `48` | Memory for the database pages of the image, in MiB. Values below `4` count as `4`. Half of it is for writes, and half for reads. |
| `--threads` | `4` | Requests handled at the same time, from `1` to `64`. It also sets the number of connections that read the image. |

Mounted by root, the files are visible to every user, according to their permissions. Mounted by anyone else, only that
user sees them, and setuid programs and device files on the mount do not work. Reading a file does not update its access
time.

## virtiofs

```bash
flocon virtiofs [OPTIONS] <IMAGE> <SOCKET>
```

Serves the image to virtual machines as a virtio-fs device. Flocon creates the Unix socket at `SOCKET`, and waits for the
hypervisor to connect to it. It serves one machine after another. When a machine leaves, Flocon syncs what it wrote, and
waits for the next one.

Nothing may be at `SOCKET`, or only a socket that no program listens on, such as one left by an earlier run: it is
replaced. A socket that another process listens on is refused, and so is anything else, such as a file, a link or the
image itself. It is left as it is, and the command stops with an error. Put the socket in a directory that only you can
write to, such as `/run/user/$UID`.

A signal (`SIGINT`, `SIGTERM` or `SIGHUP`) stops Flocon, and it removes the socket when it stops. It removes only the socket
it made: when another process has bound `SOCKET` since, that socket is left as it is. The last message says how the stop
ended: `stopped cleanly`, or `stop failed` with the reason, the `IMAGE-wal` file that keeps the changes (beside the file the image's name leads to), and the socket left in place.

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

The image must not be mounted or served: `check` refuses an image that is in use. It prints one line per problem on
standard output. With no problem, it prints nothing and exits with `0`. If it finds problems, it exits with `1`, and
prints `N problems in IMAGE` on standard error.

`check` also exits with `1`, with an error on standard error and no count, when it cannot start or finish: the image is missing,
in use, not a Flocon image, or SQLite cannot read it.

| Argument | Meaning |
| --- | --- |
| `<IMAGE>` | The image to verify. |
