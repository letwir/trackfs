#!/bin/sh
# Shared by the runtime and development images to keep FLAC versions aligned.
set -eu

version="${1:-1.5.0}"
workdir="$(mktemp -d)"
trap 'rm -rf "$workdir"' EXIT

apk add --no-cache fuse libogg libstdc++
apk add --no-cache --virtual .flac-build-deps build-base git cmake libogg-dev

git clone --depth 1 --branch "$version" https://github.com/xiph/flac.git "$workdir/flac"
# FLAC 1.5.0's replaygain helper needs explicit libm linkage on musl.
printf '\ntarget_link_libraries(replaygain_analysis m)\n' >> "$workdir/flac/src/share/replaygain_analysis/CMakeLists.txt"
cmake -S "$workdir/flac" -B "$workdir/build" \
    -DCMAKE_BUILD_TYPE=Release \
    -DBUILD_TESTING=OFF -DBUILD_DOCS=OFF -DBUILD_EXAMPLES=OFF \
    -DINSTALL_MANPAGES=OFF
cmake --build "$workdir/build" --parallel "$(getconf _NPROCESSORS_ONLN)"
cmake --install "$workdir/build"
apk del .flac-build-deps
