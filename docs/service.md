# Services

systemd runs a mount or a server for virtual machines as a service: it starts the image at boot, restarts nothing by
itself, and stops it with `flocon umount` or with a signal. The Debian, Ubuntu, Fedora, Rocky Linux, openSUSE and Arch Linux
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

`SOCKET` is in `/run/flocon`, which systemd creates for the units that use it. The hypervisor connects to that socket:
give it the rights to do so. The service is ready once the socket is listening, so a unit that depends on it starts after
the server is ready.

## Depend on a service

A unit that needs a mount names it with `Requires=` and `After=`, and starts after it is ready:

```ini
[Unit]
Requires=flocon-mount@data.service
After=flocon-mount@data.service
```

## Stop

`systemctl stop flocon-mount@data.service` runs `flocon umount` on the mount point: it unmounts, and returns once the
image is complete and no process holds it. `systemctl stop flocon-virtiofs@vm.service` sends the signal that stops
`flocon virtiofs`, which removes its socket after a clean stop. A mount is stopped cleanly at a shutdown, too.

## When a stop fails

A stop fails when the image cannot be completed: a mount that a program still uses, or a server whose image a reader still
holds. The unit is then in the `failed` state, and `systemctl status` shows it. The reason is in the journal, under the
name of the unit, with the priority of an error:

```bash
journalctl -u flocon-mount@data.service -p err
```

What follows a failed stop, which is what to do next:

- **A mount** keeps its changes in the `-wal` file beside the image, and nothing is lost. `flocon umount` fails at once,
  so systemd waits for `TimeoutStopSec` (90 seconds by default) and then kills the process. The mount point is then left
  without its process: unmount it with `sudo umount -l MOUNT_POINT`. Close the programs that use the mount first, because
  the programs that still use it get errors once it is gone.
- **A server for virtual machines** leaves its socket in place, as [the reference](reference.md#virtiofs) says, and the
  next start replaces it.

Then clear the failure and start the unit again:

```bash
sudo systemctl reset-failed flocon-mount@data.service
sudo systemctl start flocon-mount@data.service
```

The start reads the changes of the `-wal` file, as SQLite does for any image.

## Messages

`journalctl -u flocon-mount@data.service` shows what the mount said, and `journalctl -u flocon-virtiofs@vm.service` what
the server said. Add `-p err` to see errors only, or `-f` to follow them. Messages of the previous boot: `-b -1`.
