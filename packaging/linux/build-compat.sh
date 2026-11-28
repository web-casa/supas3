#!/usr/bin/env bash
# SPDX-License-Identifier: AGPL-3.0-or-later
# Builds the Linux release binary and packages inside an Ubuntu 22.04 container
# so shipped Linux artifacts stay compatible with glibc 2.35+ distributions.
#   packaging/linux/build-compat.sh <licenses-file> <out-dir>
set -euo pipefail

if [ "$#" -ne 2 ]; then
  echo "usage: $0 <licenses-file> <out-dir>" >&2
  exit 2
fi

licenses=$(realpath "$1")
out=$(mkdir -p "$2" && realpath "$2")
repo=$(cd "$(dirname "$0")/../.." && pwd)
cd "$repo"

export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo/target-compat}"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export PATH="$CARGO_HOME/bin:$PATH"

fix_ownership() {
  if [ -n "${HOST_UID:-}" ] && [ -n "${HOST_GID:-}" ]; then
    for path in "$CARGO_TARGET_DIR" "$out" "$CARGO_HOME" "$RUSTUP_HOME"; do
      if [ -n "$path" ] && [ -e "$path" ]; then
        chown -R "${HOST_UID}:${HOST_GID}" "$path" 2>/dev/null || true
      fi
    done
  fi
}
trap fix_ownership EXIT

toolchain=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml | head -1)
if [ -z "$toolchain" ]; then
  echo "could not read toolchain channel from rust-toolchain.toml" >&2
  exit 2
fi

apt_packages=(
  gcc g++ clang pkg-config
  libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev libdbus-1-dev
  libvulkan1 curl ca-certificates dpkg-dev rpm file binutils
)
if [ "${SUPAS3_COMPAT_USE_LLD:-0}" = "1" ]; then
  apt_packages+=(lld)
fi

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends "${apt_packages[@]}"

if [ "${SUPAS3_COMPAT_USE_LLD:-0}" = "1" ]; then
  export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }-C link-arg=-fuse-ld=lld"
fi

if ! command -v rustup >/dev/null 2>&1; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
    | sh -s -- -y --profile minimal --default-toolchain "$toolchain" --no-modify-path
else
  rustup toolchain install "$toolchain" --profile minimal
  rustup default "$toolchain"
fi

rustc --version --verbose
cargo build --release --locked -p supas3-app

binary="$CARGO_TARGET_DIR/release/supas3"
test -x "$binary"

# Verify the binary's dynamic symbol requirements strictly from .gnu.version_r
# (Version needs section). Fail closed if no GLIBC records are found or if any
# required version exceeds the Ubuntu 22.04 baseline:
#   GLIBC <= 2.35, GLIBCXX <= 3.4.30, CXXABI <= 1.3.13
readelf -W --version-info "$binary" | awk '
  function cmp2(a1, a2, b1, b2) {
    if (a1 != b1) return (a1 > b1) ? 1 : -1
    if (a2 != b2) return (a2 > b2) ? 1 : -1
    return 0
  }
  function cmp3(a1, a2, a3, b1, b2, b3) {
    if (a1 != b1) return (a1 > b1) ? 1 : -1
    if (a2 != b2) return (a2 > b2) ? 1 : -1
    if (a3 != b3) return (a3 > b3) ? 1 : -1
    return 0
  }
  /^Version needs section/ { in_needs = 1; next }
  in_needs && /^Version / { in_needs = 0; next }
  in_needs && /Name:[[:space:]]+/ {
    sym = $0
    sub(/^.*Name:[[:space:]]+/, "", sym)
    sub(/[[:space:]].*$/, "", sym)
    if (sym ~ /^GLIBC_/) {
      if (sym !~ /^GLIBC_[0-9]+\.[0-9]+(\.[0-9]+)?$/) {
        printf "FAIL: unexpected non-versioned GLIBC symbol requirement: %s\n", sym > "/dev/stderr"
        failed = 1
        next
      }
      ver = substr(sym, 7)
      split(ver, p, ".")
      maj = p[1] + 0; min = p[2] + 0
      glibc_count++
      if (cmp2(maj, min, max_glibc_maj, max_glibc_min) > 0) {
        max_glibc_maj = maj; max_glibc_min = min; max_glibc_str = sym
      }
      if (cmp2(maj, min, 2, 35) > 0) {
        printf "FAIL: binary requires %s (exceeds GLIBC_2.35 baseline)\n", sym > "/dev/stderr"
        failed = 1
      }
    } else if (sym ~ /^GLIBCXX_/) {
      if (sym !~ /^GLIBCXX_[0-9]+\.[0-9]+(\.[0-9]+)?$/) {
        printf "FAIL: unexpected non-versioned GLIBCXX symbol requirement: %s\n", sym > "/dev/stderr"
        failed = 1
        next
      }
      ver = substr(sym, 9)
      n = split(ver, p, ".")
      maj = p[1] + 0; min = p[2] + 0; pat = (n >= 3 ? p[3] + 0 : 0)
      glibcxx_count++
      if (cmp3(maj, min, pat, max_glibcxx_maj, max_glibcxx_min, max_glibcxx_pat) > 0) {
        max_glibcxx_maj = maj; max_glibcxx_min = min; max_glibcxx_pat = pat; max_glibcxx_str = sym
      }
      if (cmp3(maj, min, pat, 3, 4, 30) > 0) {
        printf "FAIL: binary requires %s (exceeds GLIBCXX_3.4.30 baseline)\n", sym > "/dev/stderr"
        failed = 1
      }
    } else if (sym ~ /^CXXABI_/) {
      if (sym !~ /^CXXABI_[0-9]+\.[0-9]+(\.[0-9]+)?$/) {
        printf "FAIL: unexpected non-versioned CXXABI symbol requirement: %s\n", sym > "/dev/stderr"
        failed = 1
        next
      }
      ver = substr(sym, 8)
      n = split(ver, p, ".")
      maj = p[1] + 0; min = p[2] + 0; pat = (n >= 3 ? p[3] + 0 : 0)
      cxxabi_count++
      if (cmp3(maj, min, pat, max_cxxabi_maj, max_cxxabi_min, max_cxxabi_pat) > 0) {
        max_cxxabi_maj = maj; max_cxxabi_min = min; max_cxxabi_pat = pat; max_cxxabi_str = sym
      }
      if (cmp3(maj, min, pat, 1, 3, 13) > 0) {
        printf "FAIL: binary requires %s (exceeds CXXABI_1.3.13 baseline)\n", sym > "/dev/stderr"
        failed = 1
      }
    }
  }
  END {
    if (glibc_count == 0) {
      print "FAIL: no GLIBC version requirements found in .gnu.version_r" > "/dev/stderr"
      exit 1
    }
    printf "ABI check OK: max GLIBC=%s", max_glibc_str
    if (glibcxx_count > 0) printf ", max GLIBCXX=%s", max_glibcxx_str
    if (cxxabi_count > 0) printf ", max CXXABI=%s", max_cxxabi_str
    printf "\n"
    if (failed) exit 1
  }
'

packaging/linux/package.sh "$binary" "$licenses" "$out"

shopt -s nullglob
debs=("$out"/*.deb)
if [ "${#debs[@]}" -ne 1 ]; then
  echo "FAIL: expected exactly one .deb in $out, found ${#debs[@]}" >&2
  exit 1
fi
deb="${debs[0]}"
depends=$(dpkg-deb -f "$deb" Depends)
echo "DEB Depends: $depends"
case "$depends" in
  *libc6*libvulkan1*|*libvulkan1*libc6*) ;;
  *)
    echo "FAIL: generated .deb Depends is missing expected shared library entries: $depends" >&2
    exit 1
    ;;
esac
