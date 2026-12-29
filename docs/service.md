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

- `IMAGE` is the image, and `MOUNT_POINT` an existing directory.
- An image on a disk that `/etc/fstab` mounts with `nofail`: add `RequiresMountsFor=/srv/flocon` to the unit, with
  `systemctl edit flocon-mount@data.service`, so the unit waits for that disk and does not start before it is there.
- `OPTIONS` takes the options of [`flocon mount`](reference.md#mount), such as `--cache 256 --threads 8`. Leave it empty
  for the defaults. Do not put `--daemonize` in it: the unit runs `flocon` in the foreground.

The service is ready once the filesystem is mounted, so a unit that depends on it starts after the mount. `enable --now`
returns at that point. At boot the image is mounted again, and at a shutdown the unit stops it.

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

`SOCKET` is in `/run/flocon`, which systemd creates for the units that use it. Only root can connect to the socket by default.
To let the hypervisor's user connect, give the group of that user the socket, with `systemctl edit flocon-virtiofs@vm.service`:

```ini
[Service]
Group=GROUP
UMask=0007
RuntimeDirectoryGroup=GROUP
RuntimeDirectoryMode=0750
```

`GROUP` is the group of the hypervisor's user. The directory and the socket then belong to it, and a user outside that
group cannot connect. The service is ready once the socket is listening, so a unit that depends on it starts after the
server is ready.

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
which removes its socket after a clean stop. A mount is stopped cleanly at a shutdown, too, and a stop may take minutes
after many writes: systemd waits for it (`TimeoutStopSec`, ten minutes in the units).

A mount that is unmounted by hand, with `umount` or `flocon umount`, ends its unit: the process exits and the unit is
inactive, with no failed stop.

## Remove the package

Disable the instances before the package is removed: `systemctl disable --now flocon-mount@data.service`, and the same for
each other instance. Removing the package does not disable them, and their enable links would then point at no unit.

## When a stop fails

A stop fails when the image cannot be completed: a mount that a program still uses, or a server whose image a reader still
holds. The unit is then in the `failed` state, and `systemctl status` shows it. The reason is in the journal, under the
name of the unit, with the priority of an error:

```bash
journalctl -u flocon-mount@data.service -p err
```

What follows a failed stop, which is what to do next:

- **A mount** stays as it was: still mounted, and still served by its process. Writes made after the failed stop go to
  the image, and the programs keep working. systemd does not stop a failed unit again, so `systemctl stop` changes nothing
  there. Close the programs that use the mount, then run the unmount by hand, which is what the stop ran, and clear the
  failure:

  ```bash
  sudo flocon umount /srv/data
  sudo systemctl reset-failed flocon-mount@data.service
  ```

  The kernel can still count a program as using the mount for a moment after it has exited: if `flocon umount` says the
  mount is busy just after that, run it again.

  Recent changes may be in the `-wal` file beside the image: the message names it. Do not copy the image without its
  `-wal` file. systemd does not kill the process when a stop fails.
- **A server for virtual machines** leaves its socket in place, as [the reference](reference.md#virtiofs) says, and the
  next start replaces it. Clear the failure and start it again:

  ```bash
  sudo systemctl reset-failed flocon-virtiofs@vm.service
  sudo systemctl start flocon-virtiofs@vm.service
  ```

## Messages

`journalctl -u flocon-mount@data.service` shows what the mount said, and `journalctl -u flocon-virtiofs@vm.service` what
the server said. Add `-p err` to see errors only, or `-f` to follow them. Messages of the previous boot: `-b -1`.
