# Tutorial: a virtual machine in one file

This tutorial installs a Debian system into a Flocon image, then boots a virtual machine from it. At the end, the whole
disk of the machine, every file of it, is in the single file `system.flocon`.

Flocon is a filesystem stored in one file, called an image. On your computer, the **host**, you can mount an image like a
disk. You can also serve it to a virtual machine, the **guest**, through
[virtio-fs](https://virtio-fs.gitlab.io/): the guest then uses it as its root filesystem, with no virtual disk to
partition or to format.

## What you need

- A Debian 13 host on x86-64. The commands were run there.
- Hardware virtualisation: the file `/dev/kvm` must exist.
- About 2 GB of free disk space, and 2 GB of free memory.
- [Flocon installed](install.md).

Then install QEMU, which runs the virtual machine, and debootstrap, which installs Debian into a directory:

```bash
sudo apt install qemu-system-x86 debootstrap
```

## Create the image

Make a directory to work in, and create an empty image in it:

```bash
mkdir flocon-tutorial
cd flocon-tutorial
sudo flocon mkfs system.flocon
```

The image belongs to root, like the system that goes into it. This is why the commands below use `sudo`.

## Install Debian into it

Mount the image on a directory. With `--daemonize`, the command returns once the files are there, and Flocon goes on in
the background:

```bash
mkdir mnt
sudo flocon mount --daemonize system.flocon mnt
```

Install Debian, with a kernel made for virtual machines. This downloads a few hundred megabytes, and takes a few minutes:

```bash
sudo debootstrap --include=linux-image-cloud-amd64,dbus trixie mnt
```

It ends with `I: Base system installed successfully.`

Give the guest a name, and a password for its `root` account. The password here is `flocon`: choose another one for a
machine that others can reach.

```bash
echo flocon-guest | sudo tee mnt/etc/hostname
echo 'root:flocon' | sudo chroot mnt chpasswd
```

QEMU loads the kernel of the guest itself, so copy it out of the image, together with its initramfs, the small system
that mounts the root filesystem:

```bash
sudo cp mnt/boot/vmlinuz-* vmlinuz
sudo cp mnt/boot/initrd.img-* initrd
```

Unmount the image. Flocon then saves what is left and closes it, and `flock` waits until that is done:

```bash
sudo umount mnt
sudo flock system.flocon true
```

## Serve the image

Open a **second terminal** in the same directory, and leave this command running in it:

```bash
sudo flocon virtiofs system.flocon /run/flocon.sock
```

It creates the socket `/run/flocon.sock`, the door through which the virtual machine reaches the image, and prints
`waiting for a virtual machine on /run/flocon.sock`.

## Boot the virtual machine

Back in the first terminal:

```bash
sudo qemu-system-x86_64 \
    -accel kvm -cpu host -smp 2 -m 1G \
    -object memory-backend-memfd,id=mem,size=1G,share=on -numa node,memdev=mem \
    -chardev socket,id=fs,path=/run/flocon.sock \
    -device vhost-user-fs-pci,chardev=fs,tag=flocon,queue-size=1024,num-request-queues=2 \
    -kernel vmlinuz -initrd initrd \
    -append "console=ttyS0 root=flocon rootfstype=virtiofs rw" \
    -nic none -nographic -no-reboot
```

- `share=on` lets Flocon read and write the memory of the guest. The `size` there must be the same as `-m`.
- `tag=flocon` names the filesystem, and `root=flocon rootfstype=virtiofs` makes it the root of the guest.
- `-nographic` puts the console of the guest in your terminal.

The guest starts in a few seconds, and ends with `flocon-guest login:`. Log in as `root`, with the password `flocon`.
With some processors, the kernel of the guest prints a long `WARNING` about a `W^X violation` on the way: it goes on
booting.

If it does not get there, press ++ctrl+a++ then ++x++ to stop QEMU.

## Inside the virtual machine

You are now in the guest. Look at its root filesystem, leave a file behind, and turn the machine off:

```bash
findmnt /
echo 'Written in the virtual machine' > /root/hello
poweroff
```

`findmnt` shows the source `flocon` and the type `virtiofs`. After `poweroff`, QEMU exits and you are back on the host.

## Back on the host

In the second terminal, Flocon says that the virtual machine left, and waits for the next one. Stop it with ++ctrl+c++.

Check that the image is sound. The command prints nothing when it is:

```bash
sudo flocon check system.flocon
```

The file written in the guest is in the image:

```bash
sudo flocon mount --daemonize system.flocon mnt
sudo cat mnt/root/hello
sudo umount mnt
sudo flock system.flocon true
```

## What next

- To start the machine again, serve the image and run the same QEMU command. Nothing has to be installed again.
- Copy `system.flocon`, while nothing uses it, to get a second machine or a backup: see
  [Backups](durability.md#backups).
- [Virtual machines](virtual-machines.md) explains the options of QEMU and of Flocon.
- To remove everything, delete the directory `flocon-tutorial`.
