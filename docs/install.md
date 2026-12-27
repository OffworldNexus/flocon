# Install

Flocon runs on Linux, on x86-64 and ARM64. The packages are tested on Debian 12 and 13, Ubuntu 22.04 and 24.04, Rocky
Linux 9, Fedora, openSUSE Tumbleweed, Alpine and Arch Linux.

!!! warning "Flocon is experimental"

    There are only pre-releases for now, built each time the program changes. The format of the images may still change before version 1.0. Keep a copy of what matters elsewhere.

## Packages

A script detects your distribution, then adds the Offworld Nexus repository of pre-releases and its key. After that, your
package manager installs `flocon`.

The commands of this page use `sudo`. In a root shell, or on a system without `sudo`, run them as root without it.

=== "Debian, Ubuntu"

    ```bash
    sudo apt update
    sudo apt install ca-certificates curl
    curl -fsSL https://offworld-nexus.app/install.sh | sudo sh -s -- --channel nightly
    sudo apt install flocon
    ```

=== "Fedora, Rocky"

    ```bash
    curl -fsSL https://offworld-nexus.app/install.sh | sudo sh -s -- --channel nightly
    sudo dnf install flocon
    ```

=== "openSUSE"

    ```bash
    curl -fsSL https://offworld-nexus.app/install.sh | sudo sh -s -- --channel nightly
    sudo zypper install flocon fuse3
    ```

    `fuse3` has `fusermount3`, which you need to mount without being root. openSUSE does not always install it with
    `flocon`.

=== "Alpine"

    ```bash
    url=$(wget -qO- https://dl.offworld-nexus.app/index.json |
      grep -o "https://apk[^\"]*/flocon_[^\"]*_$(uname -m)\.apk" | head -n 1)
    wget -O flocon.apk "$url"
    sudo apk update
    sudo apk add --allow-untrusted ./flocon.apk
    ```

    The Alpine repository does not work yet: `apk add flocon` fails with `package mentioned in index not found`. These
    commands install the newest package file instead. It is not signed by itself, hence `--allow-untrusted`, and it does
    not update by itself: run them again for a newer one.

=== "Arch"

    ```bash
    curl -fsSL https://offworld-nexus.app/install.sh | sudo sh -s -- --channel nightly
    sudo pacman -Syu flocon
    ```

Except on Alpine, updates then come with those of your system.

With `--dry-run` at the end of the script's line, it only prints what it would change. With `--uninstall`, it removes the
repository again, and leaves the installed packages.

## Add the repository by hand

If you prefer not to run the script (for Alpine, see above):

=== "Debian, Ubuntu"

    ```bash
    sudo apt update
    sudo apt install ca-certificates curl
    sudo install -d -m 0755 /etc/apt/keyrings
    sudo curl -fsSL https://apt.offworld-nexus.app/keyring.gpg \
      -o /etc/apt/keyrings/offworld-nexus.gpg
    sudo cp /dev/stdin /etc/apt/sources.list.d/offworld-nexus.sources <<'END'
    Types: deb
    URIs: https://apt.offworld-nexus.app
    Suites: any-distro
    Components: nightly
    Signed-By: /etc/apt/keyrings/offworld-nexus.gpg
    END
    sudo apt update
    sudo apt install flocon
    ```

=== "Fedora, Rocky"

    ```bash
    sudo cp /dev/stdin /etc/yum.repos.d/offworld-nexus.repo <<'END'
    [offworld-nexus-nightly]
    name=Offworld Nexus (Nightly)
    baseurl=https://rpm.offworld-nexus.app/nightly/$basearch/
    enabled=1
    gpgcheck=1
    repo_gpgcheck=1
    gpgkey=https://rpm.offworld-nexus.app/gpg.key
    END
    sudo dnf install flocon
    ```

=== "openSUSE"

    ```bash
    curl -fsSL https://rpm.offworld-nexus.app/gpg.key -o offworld-nexus.key
    sudo rpm --import offworld-nexus.key
    sudo cp /dev/stdin /etc/zypp/repos.d/offworld-nexus.repo <<'END'
    [offworld-nexus-nightly]
    name=Offworld Nexus (Nightly)
    baseurl=https://rpm.offworld-nexus.app/nightly/$basearch/
    enabled=1
    autorefresh=1
    type=rpm-md
    gpgcheck=1
    repo_gpgcheck=1
    gpgkey=https://rpm.offworld-nexus.app/gpg.key
    END
    sudo zypper refresh
    sudo zypper install flocon fuse3
    ```

    `fuse3` has `fusermount3`, which you need to mount without being root. openSUSE does not always install it with
    `flocon`.

=== "Arch"

    ```bash
    sudo pacman-key --init
    curl -fsSL https://arch.offworld-nexus.app/gpg.key | sudo pacman-key --add -
    sudo pacman-key --lsign-key E9DD32C63321505EBBCF86386E08120B3306C720
    sudo sh -c 'cat >>/etc/pacman.conf' <<'END'

    [offworld-nightly]
    Server = https://arch.offworld-nexus.app/nightly/$arch
    END
    sudo pacman -Syu flocon
    ```

## Any other distribution

Each pre-release also comes as an archive with one program that needs no library. These commands download the newest one
for your machine and put `flocon` in `/usr/local/bin`:

```bash
url=$(curl -fsSL https://dl.offworld-nexus.app/index.json |
  grep -o "https://[^\"]*/flocon-[^\"]*-$(uname -m)-linux.tar.gz" | head -n 1)
dir=$(mktemp -d)
curl -fsSL "$url" | tar xz -C "$dir"
sudo install -m 0755 "$dir"/flocon-*/flocon /usr/local/bin/
```

To mount without being root, you also need `fusermount3`, from the package `fuse3` of your distribution.

## From source

You need a recent stable Rust and a C compiler. SQLite is included.

```bash
git clone https://forge.offworld.nexus/OffworldNexus/flocon.git
cd flocon
cargo build --release
```

The program is `target/release/flocon`.
