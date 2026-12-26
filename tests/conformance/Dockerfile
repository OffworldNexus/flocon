# The usual torture tools for filesystems, built from pinned sources.
FROM debian:trixie-slim AS build
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends \
        ca-certificates git autoconf automake libtool gcc g++ make pkg-config \
        libc6-dev libacl1-dev libattr1-dev libaio-dev libgdbm-dev uuid-dev libuuid1 \
        xfslibs-dev libcap-dev liburing-dev gettext perl >/dev/null
RUN git clone -q https://github.com/pjd/pjdfstest /pjdfstest && cd /pjdfstest \
    && git checkout -q 03eb25706d8dbf3611c3f820b45b7a5e09a36c06 \
    && autoreconf -ifs >/dev/null 2>&1 && ./configure >/dev/null && make -s pjdfstest && git log -1 --format=%H
RUN git clone -q --depth 1 -b v2024.12.22 https://git.kernel.org/pub/scm/fs/xfs/xfstests-dev.git /xfstests \
    && cd /xfstests && make -s configure >/dev/null 2>&1 && ./configure -q >/dev/null && nice make -s -j2 >/tmp/log 2>&1 || (tail -30 /tmp/log; false)

FROM debian:trixie-slim
RUN apt-get update -qq && apt-get install -y -qq --no-install-recommends \
        perl fuse3 acl attr libcap2-bin libacl1 libaio1t64 liburing2 libgdbm6t64 procps \
        python3 sqlite3 util-linux xfsprogs bc gawk fio git gcc make libc6-dev openssl >/dev/null
COPY --from=build /pjdfstest /pjdfstest
COPY --from=build /xfstests /xfstests
RUN useradd -m fsgqa && useradd 123456-fsgqa --badname && useradd fsgqa2
