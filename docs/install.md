# Install

Flocon runs on Linux, on x86-64 and ARM64. The packages are tested on Debian 12 and 13, Ubuntu 22.04 and 24.04, Rocky
Linux 9, Fedora, openSUSE Tumbleweed, Alpine and Arch Linux.

!!! warning "Flocon is experimental"

    There are only pre-releases for now, built each time the program changes. The format of the images may still change before version 1.0. Keep a copy of what matters elsewhere.

## Packages

This script detects your distribution, then adds the Offworld Nexus repository of pre-releases and its key:

```bash
curl -fsSL https://offworld-nexus.app/install.sh | sudo sh -s -- --channel nightly
```

With `--dry-run` at the end, it only prints what it would change, and with `--uninstall` it reverts it. Then:

=== "Debian, Ubuntu"

    ```bash
    sudo apt install flocon
    ```

=== "Fedora, Rocky"

    ```bash
    sudo dnf install flocon
    ```

=== "openSUSE"

    ```bash
    sudo zypper install flocon
    ```

=== "Alpine"

    ```bash
    sudo apk add flocon
    ```

=== "Arch"

    ```bash
    sudo pacman -S flocon
    ```

Updates then come with those of your system.

## Add the repository by hand

If you prefer not to run the script:

=== "Debian, Ubuntu"

    ```bash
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

=== "Alpine"

    ```bash
    sudo wget -O /etc/apk/keys/packages@offworld.nexus.rsa.pub \
      https://apk.offworld-nexus.app/packages@offworld.nexus.rsa.pub
    echo "https://apk.offworld-nexus.app/nightly" | sudo sh -c 'cat >>/etc/apk/repositories'
    sudo apk update
    sudo apk add flocon
    ```

=== "Arch"

    ```bash
    curl -fsSL https://arch.offworld-nexus.app/gpg.key | sudo pacman-key --add -
    sudo pacman-key --lsign-key E9DD32C63321505EBBCF86386E08120B3306C720
    sudo sh -c 'cat >>/etc/pacman.conf' <<'END'

    [offworld-nightly]
    Server = https://arch.offworld-nexus.app/nightly/$arch
    END
    sudo pacman -Syu flocon
    ```

## Any other distribution

The archives on [dl.offworld-nexus.app](https://dl.offworld-nexus.app/) contain one program that needs no library. Put
`flocon` somewhere in your `PATH`.

To mount without being root, you also need `fusermount3`, from the package `fuse3` of your distribution.

## From source

You need a recent stable Rust and a C compiler. SQLite is included.

```bash
git clone https://forge.offworld.nexus/OffworldNexus/flocon.git
cd flocon
cargo build --release
```

The program is `target/release/flocon`.
