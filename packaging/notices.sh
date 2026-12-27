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
# The pins: the notices must match the toolchain that built the binary, so a change of toolchain fails here.
llvm=22.1.8
musl_sha256=d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a
libunwind_sha256=b5efebcaca80879234098e52d1725e6d9eb8fb96a19fce625d39184b705f7b6d
rustc -vV | grep -qx "LLVM version: $llvm"

{
  cat /cache/notices/crates.txt
  printf '\n%s\nThe Rust standard library (%s)\n' "$rule" "$(rustc -V)"
  printf 'From share/doc/rust/COPYRIGHT-library.html of the toolchain that built the binary.\n%s\n\n' "$rule"
  sed -f "$root/packaging/html-to-text.sed" "$sysroot/share/doc/rust/COPYRIGHT-library.html"
} >"$out/THIRD-PARTY-LICENSES.txt"

if [ "$libc" = musl ]; then
  # Alpine's musl package ships no copyright file: the one of the release it is built from.
  wget -q -O /tmp/musl.tar.gz https://musl.libc.org/releases/musl-1.2.6.tar.gz
  echo "$musl_sha256  /tmp/musl.tar.gz" | sha256sum -c -
  wget -q -O /tmp/libunwind-LICENSE.TXT "https://raw.githubusercontent.com/llvm/llvm-project/llvmorg-$llvm/libunwind/LICENSE.TXT"
  echo "$libunwind_sha256  /tmp/libunwind-LICENSE.TXT" | sha256sum -c -
  {
    printf '\n%s\nmusl libc (1.2.6): statically linked into the binary.\n' "$rule"
    printf 'From COPYRIGHT of musl-1.2.6.tar.gz.\n%s\n\n' "$rule"
    tar -xzOf /tmp/musl.tar.gz musl-1.2.6/COPYRIGHT
    printf '\n%s\nLLVM libunwind (LLVM %s): statically linked into the binary.\n' "$rule" "$llvm"
    printf 'From libunwind/LICENSE.TXT of llvm-project llvmorg-%s.\n%s\n\n' "$llvm" "$rule"
    cat /tmp/libunwind-LICENSE.TXT
  } >>"$out/THIRD-PARTY-LICENSES.txt"
fi
