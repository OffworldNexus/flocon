#!/bin/bash
# Runs in the container. Usage: inside.sh [pjdfstest|fsx|stress|crash|fulldisk|all]
set -u
image=/scratch/image mnt=/mnt/flocon failures=0
mkdir -p $mnt

start() { flocon --log-level warn --log-file /scratch/flocon.log mount --daemonize $image $mnt || exit 1; }
stop() {
    umount $mnt || { failures=$((failures + 1)); echo "FAIL: umount"; umount -l $mnt; }
    while pidof flocon >/dev/null; do sleep 0.1; done
}
fresh() { rm -f $image*; flocon --log-level warn mkfs $image || exit 1; start; }
verdict() { # name, status
    if [ "$2" = 0 ]; then echo "ok: $1"; else echo "FAIL: $1"; failures=$((failures + 1)); fi
}
check() { flocon --log-level warn check $image; verdict "$1: image is consistent" $?; }

pjdfstest() {
    fresh
    mkdir $mnt/t && cd $mnt/t || exit 1
    prove -Q -r /pjdfstest/tests >/scratch/pjdfstest.log 2>&1
    # Some environments forbid things to everyone, such as creating devices in an
    # unprivileged container. What fails on a native filesystem too is not on us.
    mkdir -p /scratch/native && cd /scratch/native || exit 1
    prove -Q -r /pjdfstest/tests >/scratch/native.log 2>&1
    failed() { grep -A99999 '^Test Summary' "$1" | grep -E '^/pjdfstest|Failed tests|^ +[0-9]'; }
    failed /scratch/pjdfstest.log >/scratch/a; failed /scratch/native.log >/scratch/b
    diff /scratch/b /scratch/a | grep '^>'; [ "${PIPESTATUS[1]}" = 1 ]
    verdict "pjdfstest: nothing fails that passes on $(stat -f -c %T /scratch)" $?
    tail -2 /scratch/pjdfstest.log
    cd /; stop; check pjdfstest
}

fsx() {
    fresh
    # Plain, then larger, then with direct I/O (what the server really stored,
    # as opposed to the cache of the kernel), then with an fsync after each write.
    for args in "-N 20000 -l 600000" "-N 10000 -l 3000000 -o 200000" "-N 10000 -Z -r 4096 -w 4096 -t 4096" "-N 5000 -y -l 300000"; do
        # shellcheck disable=SC2086
        nice /xfstests/ltp/fsx -q -S "${SEED:-0}" $args $mnt/fsx >/scratch/fsx.log 2>&1
        r=$?; verdict "fsx $args" $r; [ $r = 0 ] || tail -40 /scratch/fsx.log
        rm -f $mnt/fsx*
    done
    stop; check fsx
}

stress() {
    fresh
    timeout 600 nice /xfstests/ltp/fsstress -d $mnt/s -p 4 -n 4000 -s "${SEED:-1}" >/scratch/stress.log 2>&1
    verdict fsstress $?
    find $mnt/s -type f -print0 | sort -z | xargs -0 md5sum >/scratch/before
    find $mnt/s -printf '%P %y %m %n %s %l\n' | sort >>/scratch/before
    stop; check fsstress; start
    find $mnt/s -type f -print0 | sort -z | xargs -0 md5sum >/scratch/after
    find $mnt/s -printf '%P %y %m %n %s %l\n' | sort >>/scratch/after
    cmp /scratch/before /scratch/after; verdict "fsstress: same files after a remount" $?
    rm -rf $mnt/s; verdict "fsstress: everything can be deleted" $?
    stop; check "fsstress, emptied"
}

crash() {
    fresh
    for i in 1 2 3 4 5 6; do
        echo "precious $i" >$mnt/kept-$i; sync $mnt/kept-$i
        nice /xfstests/ltp/fsstress -d $mnt/s -p 3 -n 100000 -s "$i" >/dev/null 2>&1 &
        sleep $((2 + i % 3))
        pkill -9 -x flocon; pkill -9 fsstress; wait 2>/dev/null
        umount -l $mnt
        # A thread in the middle of a disk write outlives the main one, which is
        # all that pidof sees. The lock goes with the last of them.
        flock $image true
        check "kill $i"; start
        for j in $(seq "$i"); do [ "$(cat $mnt/kept-"$j")" = "precious $j" ] || verdict "kill $i: synced file $j" 1; done
    done
    stop; check "after the kills"
}

fulldisk() {
    # The ignored tests of tests/full_disk.rs: they need the rights this container has
    # (a user namespace, a mount, /dev/fuse), and run against the binary under test.
    full_disk --ignored --test-threads=1 --nocapture >/scratch/full_disk.log 2>&1
    status=$?
    grep -E '^test |test result|^(margin|refused|partial|commit|late|store|copy):' /scratch/full_disk.log
    # Zero tests run would pass silently: some must have run, and all must pass.
    [ "$status" = 0 ] && grep -qE 'test result: ok. [1-9][0-9]* passed' /scratch/full_disk.log
    verdict "full_disk: the tests that need a mount" $?
    [ "$status" = 0 ] || tail -60 /scratch/full_disk.log
}

case ${1:-all} in
all) pjdfstest; fsx; stress; crash; fulldisk ;;
*) for t in "$@"; do $t; done ;;
esac
echo "failures: $failures"
[ $failures = 0 ]
