#!/bin/sh
# The licence texts of one binary, beyond its crates (packaging/notices.hbs): the Rust standard library, which every
# binary contains, and for the static musl binary also musl libc and LLVM's libunwind, which it links in.
# Runs in the build container of that libc, after cargo about has written /cache/notices/crates.txt.
# Usage: sh packaging/notices.sh gnu|musl
set -eu

libc=$1
root=$(cd "$(dirname "$0")/.." && pwd)
out=/cache/notices/$libc
rule='================================================================================'
mkdir -p "$out"

sysroot=$(rustc --print sysroot)
# The pins: the notices must match the toolchain that built the binary, so a change of toolchain fails here, with the
# reason printed.
fail() { echo "notices: $*" >&2; exit 1; }
llvm=22.1.8
musl=1.2.5
musl_sha256=a9a118bbe84d8764da0ea0d28b3ab3fae8477fc7e4085d90102b8596fc7c75e4
libunwind_sha256=b5efebcaca80879234098e52d1725e6d9eb8fb96a19fce625d39184b705f7b6d
rustc -vV | grep -qx "LLVM version: $llvm" || fail "the toolchain is not LLVM $llvm: update llvm= and libunwind_sha256 here"
if [ "$libc" = musl ]; then
  # The libc.a of the toolchain's static musl target: its version object (version.lo) says which musl it was built from.
  host=$(rustc -vV | sed -n 's/^host: //p')
  libc_a="$sysroot/lib/rustlib/$host/lib/self-contained/libc.a"
  built=$(ar p "$libc_a" version.lo | strings -n 3 | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' | head -n 1 || true)
  [ "$built" = "$musl" ] || fail "the toolchain's libc.a is musl $built, not $musl: update musl= and musl_sha256 here"
fi

{
  cat /cache/notices/crates.txt
  printf '\n%s\nThe Rust standard library (%s)\n' "$rule" "$(rustc -V)"
  printf 'From share/doc/rust/COPYRIGHT-library.html of the toolchain that built the binary.\n%s\n\n' "$rule"
  sed -f "$root/packaging/html-to-text.sed" "$sysroot/share/doc/rust/COPYRIGHT-library.html"
} >"$out/THIRD-PARTY-LICENSES.txt"

if [ "$libc" = musl ]; then
  # The static binary links the libc.a of the toolchain, which is musl 1.2.5 (with security patches): Alpine's own musl
  # package ships no copyright file, so the notice is that of the upstream release, checked by hash.
  wget -q -O /tmp/musl.tar.gz "https://musl.libc.org/releases/musl-$musl.tar.gz"
  echo "$musl_sha256  /tmp/musl.tar.gz" | sha256sum -c - || fail "musl $musl tarball hash differs from the pin"
  wget -q -O /tmp/libunwind-LICENSE.TXT "https://raw.githubusercontent.com/llvm/llvm-project/llvmorg-$llvm/libunwind/LICENSE.TXT"
  echo "$libunwind_sha256  /tmp/libunwind-LICENSE.TXT" | sha256sum -c - || fail "libunwind LICENSE.TXT hash differs from the pin"
  {
    printf '\n%s\nmusl libc (%s): statically linked into the binary (the libc.a that the toolchain ships).\n' "$rule" "$musl"
    printf 'From COPYRIGHT of musl-%s.tar.gz.\n%s\n\n' "$musl" "$rule"
    tar -xzOf /tmp/musl.tar.gz "musl-$musl/COPYRIGHT"
    printf '\n%s\nLLVM libunwind (LLVM %s): statically linked into the binary.\n' "$rule" "$llvm"
    printf 'From libunwind/LICENSE.TXT of llvm-project llvmorg-%s.\n%s\n\n' "$llvm" "$rule"
    cat /tmp/libunwind-LICENSE.TXT
  } >>"$out/THIRD-PARTY-LICENSES.txt"
fi
