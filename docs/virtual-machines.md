# Virtual machines

Flocon can serve an image to a virtual machine as a [virtio-fs](https://virtio-fs.gitlab.io/) device. The guest needs
nothing special: Linux has the driver since version 5.4.

## Share an image with QEMU

Start Flocon first. It creates the socket and waits:

```bash
flocon virtiofs disk.flocon /run/user/$UID/flocon.sock
```

A socket left by an earlier run is replaced. A socket that another process listens on is refused, and so is any other
file at that path, the image included: the command stops with an error, and leaves the file as it is.

Then add these options to QEMU:

```bash
qemu-system-x86_64 \
    -accel kvm -m 2G -smp 4 \
    -object memory-backend-memfd,id=mem,size=2G,share=on -numa node,memdev=mem \
    -chardev socket,id=fs,path=/run/user/$UID/flocon.sock \
    -device vhost-user-fs-pci,chardev=fs,tag=flocon,queue-size=1024,num-request-queues=4 \
    ...
```

- The memory must be shared (`share=on`): Flocon reads and writes it directly. Its size must equal that of `-m`.
- `num-request-queues` is the number of request queues the guest uses, from `1` to `63`. Flocon offers 63, so any number
  up to that works, and there is no option for it on the Flocon side. Usually one per virtual CPU.

In the guest:

```bash
mount -t virtiofs flocon /mnt
```

Flocon serves one machine after another. When QEMU stops, start it again and it reconnects.

## Boot from an image

The [tutorial](tutorial.md) does this from start to end. In short:

Fill an image with a system, for instance on the host as root:

```bash
flocon mkfs system.flocon
flocon mount --daemonize system.flocon /mnt
debootstrap stable /mnt
umount /mnt
```

Then share it as above, and give the guest's kernel these arguments. It needs the `virtiofs` and `virtio_pci` drivers,
built in or in the initramfs:

```
root=flocon rootfstype=virtiofs rw
```

The kernel itself is loaded by QEMU, with `-kernel` and `-initrd`.

## Databases and other demanding programs

Nothing to configure: `fsync` in the guest returns once the data is on the disk of the host. See
[Durability](durability.md).

File locks work between the programs of the guest. DAX is not supported.
