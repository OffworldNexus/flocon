# syntax=docker/dockerfile:1
#
# Two images come out of this file:
#
#   --target tools  -> flocon-bench        QEMU, virtiofsd, mkfs, guest kernels
#   --target guest  -> flocon-bench-guest  userland of the benchmark VM (exported
#                                          to an ext4 image, and used directly
#                                          for the host-* backends)
#
# Everything runs under nice: the build shares its machine with other work.

FROM debian:trixie AS base
# Undo the Docker tweaks: they turn off dpkg's fsync and service start-up, which
# are precisely what this suite wants to exercise.
RUN rm -f /etc/dpkg/dpkg.cfg.d/docker* /etc/apt/apt.conf.d/docker* /usr/sbin/policy-rc.d
ENV DEBIAN_FRONTEND=noninteractive LC_ALL=C.UTF-8


# --- Guest kernels and initramfs ---------------------------------------------
# The cloud kernel has no 9p (CONFIG_NET_9P is not set), so the 9p backend boots
# the generic kernel of the same version. Only the modules of this initramfs are kept:
# virtio, 9p, and dm_delay, which gives `slow-disk` its cost per flush.
FROM base AS kernel
RUN set -eu; apt-get update -qq; \
    nice -n19 apt-get install -y -qq --no-install-recommends \
        initramfs-tools busybox-static zstd kmod >/dev/null; \
    sed -i 's/^MODULES=.*/MODULES=list/; s/^BUSYBOX=.*/BUSYBOX=y/' /etc/initramfs-tools/initramfs.conf; \
    printf '%s\n' virtio_pci virtio_blk virtio_console virtio_rng ext4 overlay virtiofs \
        9p 9pnet_virtio dm_mod dm_delay >/etc/initramfs-tools/modules; \
    mkdir -p /out /tmp/k; cd /tmp/k; \
    for flavour in cloud generic; do \
        case $flavour in cloud) meta=linux-image-cloud-amd64;; *) meta=linux-image-amd64;; esac; \
        pkg=$(apt-cache depends "$meta" | sed -n 's/^ *Depends: //p' | head -1); \
        ver=${pkg#linux-image-}; \
        apt-get download -qq "$pkg"; \
        nice -n19 dpkg-deb --fsys-tarfile "$pkg"_*.deb | tar -x -C / --keep-directory-symlink; \
        depmod "$ver"; \
        nice -n19 mkinitramfs -o "/out/initrd-$flavour" "$ver"; \
        cp "/boot/vmlinuz-$ver" "/out/vmlinuz-$flavour"; \
        echo "$ver" >"/out/version-$flavour"; \
        rm -rf ./*.deb "/usr/lib/modules/$ver" "/boot/"*"$ver"; \
    done; \
    rm -rf /var/lib/apt/lists/*


# --- Root of the full-OS test ------------------------------------------------
FROM base AS osroot
RUN set -eu; apt-get update -qq; \
    nice -n19 apt-get install -y -qq --no-install-recommends \
        systemd-sysv udev dbus kmod procps python3 locales tzdata >/dev/null; \
    apt-get clean; rm -rf /var/lib/apt/lists/* /var/cache/debconf/*-old


# --- Local package repository, resolved against osroot ------------------------
FROM osroot AS debs
RUN set -eu; apt-get update -qq; mkdir -p /repo; \
    nice -n19 apt-get install -y -qq --no-install-recommends --download-only \
        postgresql-17 debsums hello sqlite3 git >/dev/null; \
    mv /var/cache/apt/archives/*.deb /repo/; \
    rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin

FROM base AS repo
COPY --from=debs /repo /repo
RUN set -eu; apt-get update -qq; \
    nice -n19 apt-get install -y -qq --no-install-recommends apt-utils >/dev/null; \
    cd /repo; apt-ftparchive packages . >Packages; apt-ftparchive release . >/tmp/Release; \
    mv /tmp/Release Release; rm -rf /var/lib/apt/lists/* /var/cache/apt/*


# --- Source trees: a slice of Linux, and Lua to compile -----------------------
FROM base AS sources
RUN set -eu; sed -i 's/^Types: deb$/Types: deb deb-src/' /etc/apt/sources.list.d/debian.sources; \
    apt-get update -qq; \
    nice -n19 apt-get install -y -qq --no-install-recommends zstd xz-utils dpkg-dev >/dev/null; \
    mkdir -p /out /tmp/w; cd /tmp/w; \
    pkg=$(apt-cache depends linux-source | sed -n 's/^ *Depends: //p' | head -1); \
    apt-get download -qq "$pkg"; dpkg-deb --fsys-tarfile "$pkg"_*.deb \
        | tar -xO --wildcards './usr/src/linux-source-*.tar.xz' \
        | nice -n19 tar -xJ --strip-components=1 --one-top-level=linux --wildcards \
            '*/kernel/*' '*/mm/*' '*/include/*' '*/fs/*' '*/lib/*' '*/block/*' '*/ipc/*'; \
    find linux -mindepth 1 -maxdepth 1 ! -name kernel ! -name mm ! -name include \
        ! -name fs ! -name lib ! -name block ! -name ipc -exec rm -rf {} +; \
    nice -n19 tar -c linux | nice -n19 zstd -q -10 -o /out/linux-full.tar.zst; \
    nice -n19 tar -c linux/kernel linux/mm linux/block linux/ipc | nice -n19 zstd -q -10 -o /out/linux-small.tar.zst; \
    apt-get source -qq --download-only lua5.4; \
    mkdir lua; tar -xf lua5.4_*.orig.tar.* -C lua --strip-components=1; \
    tar -c lua | zstd -q -o /out/lua.tar.zst; \
    cd /; rm -rf /tmp/w /var/lib/apt/lists/* /var/cache/apt/*


# --- Benchmark guest ----------------------------------------------------------
FROM base AS guest
RUN set -eu; apt-get update -qq; \
    nice -n19 apt-get install -y -qq --no-install-recommends \
        python3 fio postgresql-17 git sqlite3 gcc libc6-dev make zstd xz-utils \
        kmod procps fuse3 attr >/dev/null; \
    pg_dropcluster 17 main || true; \
    apt-get clean; rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin; \
    mkdir -p /mnt/test /srv
COPY --from=repo /repo /srv/repo
COPY --from=sources /out /srv/src
# apt owns lists/partial, which the clean-up of osroot took away.
RUN --mount=type=bind,from=osroot,target=/osroot,rw \
    install -d -o 42 -g 0 -m 700 /osroot/var/lib/apt/lists/partial; \
    nice -n19 tar -C /osroot --xattrs --one-file-system --exclude=./dev/* --exclude=./proc/* \
        --exclude=./sys/* --exclude=./run/* -c . | nice -n19 zstd -q -6 -o /srv/osroot.tar.zst
COPY flocon-init /sbin/flocon-init


# --- Host side tools ----------------------------------------------------------
FROM base AS tools
RUN set -eu; apt-get update -qq; \
    nice -n19 apt-get install -y -qq --no-install-recommends \
        qemu-system-x86 qemu-utils virtiofsd e2fsprogs libarchive13t64 fio python3 \
        sqlite3 strace procps fuse3 >/dev/null; \
    apt-get clean; rm -rf /var/lib/apt/lists/* /var/cache/apt/*.bin
COPY --from=kernel /out /kernel
