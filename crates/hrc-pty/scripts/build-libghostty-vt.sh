#!/usr/bin/env bash
# Build libghostty-vt (static) from scriptable-ghostty at the pinned commit.
# Only reached when moving the pin (vendor-libghostty-vt.sh) or with
# HRC_PTY_BUILD_VT=1; the default build links vendor/<commit>/.
#
#   build-libghostty-vt.sh <commit> <out-dir> [native|x86_64-pc-windows-msvc]
#
# Clones the fork (GHOSTTY_REPO, default ~/praesidium/scriptable-ghostty) into
# <out-dir>/src (temporary directory for Windows), builds the libghostty-vt
# static lib with zig 0.17 (ZIG overrides), and writes <out-dir>/COMMIT last so a
# half-built dir is never mistaken for a finished one.
set -euo pipefail

commit="$1"
out="$2"
target="${3:-native}"
repo="${GHOSTTY_REPO:-$HOME/praesidium/scriptable-ghostty}"
zig="${ZIG:-zig}"
"$zig" version 2>/dev/null | grep -q '^0\.17\.' || { echo "zig 0.17.x required: put it on PATH or set ZIG" >&2; exit 1; }

mkdir -p "$out"
src="$out/src"
case "$target" in
  native) ;;
  x86_64-pc-windows-msvc)
    # Apply only build-system changes to a disposable copy of the shared pin.
    # A global zig --libc would also target the macOS build runner at MSVC.
    xwin="${XWIN_ROOT:-$HOME/Library/Caches/cargo-xwin/xwin}"
    test -f "$xwin/sdk/include/ucrt/stdlib.h" || {
      echo "Missing xwin SDK at $xwin. Populate cargo-xwin's cache or set XWIN_ROOT." >&2
      exit 1
    }
    src="$(mktemp -d "${SCRATCH:-/tmp}/ghostty-vt.XXXXXX")"
    trap 'rm -rf "$src"' EXIT
    ;;
  *) echo "Unsupported VT build target: $target" >&2; exit 1 ;;
esac
if [ ! -d "$src/.git" ]; then
  git clone --quiet --no-checkout "$repo" "$src"
fi
git -C "$src" cat-file -e "$commit^{commit}" 2>/dev/null || git -C "$src" fetch --quiet origin
git -C "$src" checkout --quiet --detach "$commit"
resolved="$(git -C "$src" rev-parse HEAD)"
[ "$resolved" = "$commit" ] || { echo "checkout resolved $resolved, want $commit" >&2; exit 1; }

rm -rf "$out/zig-out" "$out/COMMIT"
args=(-Demit-lib-vt=true -Doptimize=ReleaseFast --prefix "$out/zig-out")
archive=libghostty-vt.a
if [ "$target" = x86_64-pc-windows-msvc ]; then
  git -C "$src" apply "$(cd "$(dirname "$0")" && pwd)/windows-vt.patch"
  export XWIN_LIBC="$src/xwin-libc.txt"
  cat >"$XWIN_LIBC" <<EOF
include_dir=$xwin/sdk/include/ucrt
sys_include_dir=$xwin/crt/include
cc_dir=
crt_dir=$xwin/sdk/lib/ucrt/x86_64
msvc_lib_dir=$xwin/crt/lib/x86_64
kernel32_lib_dir=$xwin/sdk/lib/um/x86_64
darwin_sdk_dir=
EOF
  args=(windows-vt -Dtarget=x86_64-windows-msvc -Dsimd=true -Dstrip=true "${args[@]}")
  archive=ghostty-vt.lib
fi
( cd "$src" && "$zig" build "${args[@]}" )
test -s "$out/zig-out/lib/$archive"
version="$(sed -n 's/^ *\.version = "\(.*\)",/\1/p' "$src/build.zig.zon" | head -1)"
echo "$version" > "$out/VERSION"
echo "$resolved" > "$out/COMMIT"
echo "libghostty-vt $version @ $resolved -> $out/zig-out/lib/$archive"
