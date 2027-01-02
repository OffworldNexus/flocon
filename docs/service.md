# Services

systemd runs a mount or a server for virtual machines as a service: it starts the image at boot, restarts nothing by
itself, and stops it with `systemctl stop`. The Debian, Ubuntu, Fedora, Rocky Linux, openSUSE and Arch Linux
packages ship two template units: `flocon-mount@.service` mounts an image, and `flocon-virtiofs@.service` serves one to
virtual machines. The packages enable nothing. Alpine has no systemd and gets no units: without systemd, nothing changes.

## Set up a mount

Each instance reads one file in `/etc/flocon/`: `mount-NAME.conf` for the instance `flocon-mount@NAME.service`.

```bash
sudo mkdir -p /srv/flocon /srv/data
sudo flocon mkfs /srv/flocon/data.flocon
sudo tee /etc/flocon/mount-data.conf >/dev/null <<'EOF'
IMAGE=/srv/flocon/data.flocon
MOUNT_POINT=/srv/data
OPTIONS=
EOF
sudo systemctl enable --now flocon-mount@data.service
```

- `IMAGE` is the image, and `MOUNT_POINT` an existing directory. Two instances must not share an `IMAGE` or a
  `MOUNT_POINT`.
- `OPTIONS` takes the options of [`flocon mount`](reference.md#mount), such as `--cache 256 --threads 8`. Leave it empty
  for the defaults. Do not put `--daemonize` in it: the unit runs `flocon` in the foreground.
- An image on a disk that `/etc/fstab` mounts with `nofail` starts before that disk is there, unless the unit waits for
  it. Add a `[Unit]` section to the unit, with `systemctl edit flocon-mount@data.service`:

  ```ini
  [Unit]
  RequiresMountsFor=/srv/flocon
  ```

The service is ready once the filesystem is mounted, so a unit that depends on it starts after the mount. `enable --now`
returns at that point. A start that takes longer than the default 90 seconds is waited for, up to ten minutes
(`TimeoutStartSec` in the units). At boot the image is mounted again, and at a shutdown the unit stops it. If the last stop
failed on a failed flush, and no link or copy of its log could be made, that boot starts on the original: see
[what a start still opens](durability.md#what-a-start-still-opens). If a failed flush or sync of the image kept its log as
`IMAGE-wal.failed`, the unit refuses the image instead, and fails with the reason: recover from a copy of the image and its
log, as [after a failed flush](durability.md#after-a-failed-flush) says, and do not remove the kept name to make the unit start.
Otherwise, stop the unit before it starts, or disable it, and do the same.

## Set up a server for virtual machines

Each instance reads `virtiofs-NAME.conf` for `flocon-virtiofs@NAME.service`:

```bash
sudo flocon mkfs /srv/flocon/vm.flocon
sudo tee /etc/flocon/virtiofs-vm.conf >/dev/null <<'EOF'
IMAGE=/srv/flocon/vm.flocon
SOCKET=/run/flocon/vm.sock
OPTIONS=
EOF
sudo systemctl enable --now flocon-virtiofs@vm.service
```

`SOCKET` is in `/run/flocon`, which systemd creates for the units that use it. All the instances share that directory, so
each needs its own socket name in it. Only root can connect to a socket by default. To let the hypervisor's user connect,
give every instance the group of that user, on the template, with `systemctl edit flocon-virtiofs@.service`:

```ini
[Service]
Group=GROUP
UMask=0007
RuntimeDirectoryMode=0750
```

Put it on the template, not on one instance. Each start gives the shared directory, and the sockets in it, the group of the
instance that starts: a drop-in on one instance takes the group away from the sockets of the others. `GROUP` is the group
of the hypervisor's user. The directory and the sockets then belong to it, and a user outside that group cannot connect. Every member of that group
can read and change everything in every image served through these sockets, so use a dedicated group for the hypervisor's
users, not a broad one such as `kvm`.
The service is ready once the socket is listening, so a unit that depends on it starts after the server is ready.

## Depend on a service

A unit that needs a mount names it with `Requires=` and `After=`, and starts after it is ready:

```ini
[Unit]
Requires=flocon-mount@data.service
After=flocon-mount@data.service
```

## Stop

`systemctl stop flocon-mount@data.service` runs `flocon umount` on the mount point: it unmounts, and returns once the
image is complete and no process holds it. systemd sends no signal to the mount's process: the process unmounts only
when `flocon umount` says so. `systemctl stop flocon-virtiofs@vm.service` sends the signal that stops `flocon virtiofs`,
which removes its socket after a clean stop. A stop may take minutes after many writes: systemd waits for it
(`TimeoutStopSec`, ten minutes in the units).

At a shutdown the unit stops the mount the same way. When a program still holds the mount, that stop fails as described
below, and the final kill of the shutdown ends the process without a clean stop. Everything that an `fsync` returned for
survives that, as it survives a crash; the writes after the last `fsync` may be lost. See [durability](durability.md).

A mount that is unmounted by hand, with `umount` or `flocon umount`, ends its unit: the process exits and the unit is
inactive, with no failed stop.

## Remove the package

Disable the instances before the package is removed: `systemctl disable --now flocon-mount@data.service`, and the same for
each other instance. Removing the package does not disable them, and their enable links would then point at no unit.

## When a stop fails

A stop fails when the image cannot be completed. The unit is then in the `failed` state, `systemctl status` shows it, and
the reason is in the journal, under the name of the unit, with the priority of an error:

```bash
journalctl -u flocon-mount@data.service -p err
```

What is left after a failed stop depends on the cause:

- **A program still uses the mount.** The mount stays as it was: still mounted, and served by its process. Writes made
  after the failed stop go to the image, and the programs keep working. systemd does not stop a failed unit again, so
  `systemctl stop` changes nothing. Close the programs that use the mount, then run the unmount by hand, which is what
  the stop ran, and clear the failure:

  ```bash
  sudo flocon umount /srv/data
  sudo systemctl reset-failed flocon-mount@data.service
  ```

  The kernel can count a program as using the mount for a moment after it has exited: if `flocon umount` says the mount is
  busy just after that, run it again. systemd does not kill the process when a stop fails.

- **The log cannot be folded into the image.** A reader still holds the image, or a full disk stops the store. The mount
  is then gone: the stop unmounts first, and only then fails to complete the image. The changes are in the log, and the
  message names the file: the `-wal` beside the image, or `IMAGE-wal.failed` when a failed flush or sync kept it. Do not copy
  the image without that file. If a flush failed, stop here: copy the image and that file as a pair, and recover from the copy,
  as [after a failed flush](durability.md#after-a-failed-flush) says. Do not start the unit on the original. A reader that
  closes last can delete the `-wal` after a failed sync of the image, which is why that failure keeps the log as
  `IMAGE-wal.failed`, and the unit refuses the image while that name exists.

  Otherwise, when the reader has ended, or the disk has room again, start the unit, which reads the log, and then stop it
  cleanly, which folds the log into the image:

  ```bash
  sudo systemctl reset-failed flocon-mount@data.service
  sudo systemctl start flocon-mount@data.service
  sudo systemctl stop flocon-mount@data.service
  ```

- **A server for virtual machines** leaves its socket in place, as [the reference](reference.md#virtiofs) says, and the
  next start replaces it. If a flush failed, stop here: do not start the unit on the original, but recover from a copy of the
  image and its log, as [after a failed flush](durability.md#after-a-failed-flush)
  says. Otherwise clear the failure and start it again:

  ```bash
  sudo systemctl reset-failed flocon-virtiofs@vm.service
  sudo systemctl start flocon-virtiofs@vm.service
  ```

A crash, or a kill for lack of memory, of the process is not a failed stop: the mount may stay dead, and programs get
`Transport endpoint is not connected`. See [troubleshooting](troubleshooting.md#while-mounted) for how to remove it.

## Messages

`journalctl -u flocon-mount@data.service` shows what the mount said, and `journalctl -u flocon-virtiofs@vm.service` what
the server said. Add `-p err` to see errors only, or `-f` to follow them. Messages of the previous boot: `-b -1`.
