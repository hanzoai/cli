#!/usr/bin/env bash
# release-build.sh RUST_TARGET test|build
#
# One leg of .hanzo/workflows/release-matrix.yml. It runs INSIDE hanzoai/ci's
# bin/rust-toolchain, whose compiler lives in a temporary directory only as long
# as this command does, so everything that needs rustc happens here:
#
#   1. fetch the locked dependencies;
#   2. add the target's standard library (the shared tool carries only the
#      runner's own);
#   3. run the gate (`test`, the linux-amd64 leg), then cross-build `hanzo`.
set -euo pipefail
die() { echo "::error::release-build: $*" >&2; exit 1; }
[ $# -eq 2 ] || die 'expected RUST_TARGET test|build'
target=$1 mode=$2
eval "${RETRY:?the workflow defines RETRY}"
case "$mode" in test|build) ;; *) die "unknown mode: $mode" ;; esac

# Named now, so a test that moves HOME still finds what was fetched here.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export CARGO_NET_GIT_FETCH_WITH_CLI=true

# Cargo's own retries cover crate downloads over a slow Factory; its git fetches
# go through the git CLI, which only `retry` repeats.
CARGO_NET_RETRY=10 CARGO_HTTP_TIMEOUT=120 GIT_TERMINAL_PROMPT=0 retry "cargo fetch" cargo fetch --locked

host=$(rustc -vV | awk '$1=="host:" {print $2}')
if [ "$target" != "$host" ]; then
  # xz_hash entries of channel-rust-1.100.1.toml, 2026-11-27, the release
  # bin/rust-toolchain pins. Move them together.
  version=1.100.1
  case "$target" in
    aarch64-unknown-linux-gnu) sum=0d3133492cb063e54073458f05dc59d7ec05a944f6942f47854b6aef74b6ec26 ;;
    x86_64-pc-windows-gnu) sum=3a0f58898d137dd68c8cfc3533989914420d7f4135cde62fbefec2d9a83058d6 ;;
    x86_64-apple-darwin) sum=c3e882195d02fc6af0444a67e2929431f041d867ca1018a853acb61052108c4c ;;
    aarch64-apple-darwin) sum=8095a1b29a4ea8cc9233515a47aacc7708c2ff79a5b9b914242ce4dff1627b84 ;;
    *) die "no pinned standard library for $target" ;;
  esac
  [ "$(rustc -V | awk '{print $2}')" = "$version" ] || die "the compiler is not $version"
  sysroot=$(rustc --print sysroot)
  [ -w "$sysroot/lib/rustlib" ] || die "cannot add $target to a read-only toolchain at $sysroot"
  name=rust-std-$version-$target
  file=${RUNNER_TEMP:-/tmp}/$name.tar.xz
  curl -fsSL --proto '=https' --retry 12 --retry-delay 10 --retry-all-errors --retry-connrefused --connect-timeout 20 "https://static.rust-lang.org/dist/2026-11-27/$name.tar.xz" -o "$file"
  printf '%s  %s\n' "$sum" "$file" | sha256sum -c -
  tar -xJf "$file" -C "$sysroot" --strip-components=2 "$name/rust-std-$target"
  rm -f "$file"
fi

if [ "$mode" = test ]; then bash scripts/release-test.sh; fi
cargo zigbuild --release --bin hanzo --locked --target "$target"
