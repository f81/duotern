#!/usr/bin/env bash
# Builds the Go library of lib/tailnet/go (tsnet, Tailscale's embeddable node)
# as a C shared library and prints its path.
#
#   tools/tailnet/build.sh TARGET OUT_DIR
#
# TARGET is aarch64-linux-android (the APK's lib/arm64-v8a),
# x86_64-linux-android (lib/x86_64) or host (this machine, for the tests:
# libstencil_tailnet.dylib on macOS, .so on Linux). The Android libraries are
# cgo builds with the NDK's clang (tools/android/env.sh), linked for 16 KiB
# pages and named libstencil_tailnet.so inside, which the loader keeps as
# their soname. omit.txt names the Tailscale features left out of every build.
# The build is skipped while the sources (everything in lib/tailnet/go but its
# tests and test network), this script, omit.txt, the target and the Go and NDK
# versions are those the library in OUT_DIR was built from: their digest sits
# beside it.
#
# Go is needed. lib/tailnet/go/go.mod names the toolchain it wants, which Go
# fetches itself when the installed one is older (GOTOOLCHAIN=local, as the CI
# image sets, builds with the installed one only).
set -euo pipefail
cd "$(dirname "$0")/../.."

if (($# != 2)); then
	echo "usage: tools/tailnet/build.sh TARGET OUT_DIR" >&2
	exit 2
fi
target=$1 out=$2

if ! command -v go >/dev/null; then
	echo "tailnet: Go is not installed, and the tailnet library is written in it." >&2
	echo "  macOS: brew install go    Linux: https://go.dev/dl" >&2
	echo "  Any release from the one go.mod names (lib/tailnet/go/go.mod) will do: Go fetches that toolchain itself." >&2
	exit 1
fi

src=lib/tailnet/go
lib=libstencil_tailnet.so
ldflags=''
ndk=''
case $target in
aarch64-linux-android | x86_64-linux-android)
	source tools/android/env.sh
	goos=android
	if [[ $target == aarch64-* ]]; then
		goarch=arm64 cc=$CC_aarch64_linux_android
	else
		goarch=amd64 cc=$CC_x86_64_linux_android
	fi
	if [[ ! -x $cc ]]; then
		echo "tailnet: $cc is missing: the NDK at $ANDROID_NDK_HOME has no clang for API level $ANDROID_API" >&2
		exit 1
	fi
	ndk=$(sed -n 's/^Pkg.Revision *= *//p' "$ANDROID_NDK_HOME/source.properties")
	ldflags="-Wl,-z,max-page-size=16384 -Wl,-z,common-page-size=16384 -Wl,-soname,$lib"
	;;
host)
	goos=$(go env GOHOSTOS) goarch=$(go env GOHOSTARCH) cc=''
	[[ $goos == darwin ]] && lib=libstencil_tailnet.dylib
	;;
*)
	echo "tailnet: TARGET is aarch64-linux-android, x86_64-linux-android or host, not '$target'" >&2
	exit 2
	;;
esac

# `-tags` takes a comma-separated list.
tags=$(awk '{ sub(/#.*/, "") } { for (i = 1; i <= NF; i++) printf "%sts_omit_%s", (n++ ? "," : ""), $i }' tools/tailnet/omit.txt)
# The toolchain go.mod selects, which the build below uses.
toolchain=$(cd "$src" && go env GOVERSION)
digest=$({
	echo "$target $toolchain ${ndk:-none} ${cc:-cc} $tags"
	find "$src" \( -type d \( -name cmd -o -name testdata \) -o -name '*_test.go' \) -prune -o -type f \
		-exec shasum -a 256 {} + | LC_ALL=C sort -k2
	shasum -a 256 tools/tailnet/build.sh tools/tailnet/omit.txt
} | shasum -a 256)
digest=${digest%% *}

stamp=$out/$lib.digest
if [[ -f $out/$lib && -f $stamp && $(<"$stamp") == "$digest" ]]; then
	echo "$out/$lib"
	exit 0
fi

mkdir -p "$out"
rm -f "$stamp"
stage=$(mktemp -d "$out/.build.XXXXXX")
trap 'rm -rf "$stage"' EXIT
stage=$(cd "$stage" && pwd)
build_env=(CGO_ENABLED=1 GOOS="$goos" GOARCH="$goarch" GOWORK=off)
[[ -n $cc ]] && build_env+=(CC="$cc")
[[ -n $ldflags ]] && build_env+=(CGO_LDFLAGS="$ldflags")
# The build writes libstencil_tailnet.h beside the library; the stage directory takes it along.
(
	cd "$src"
	env "${build_env[@]}" go build -buildmode=c-shared -trimpath -buildvcs=false -tags "$tags" \
		-ldflags "-s -w -buildid=" -o "$stage/$lib" .
)
mv "$stage/$lib" "$out/$lib"
echo "$digest" >"$stamp"
echo "$out/$lib"
