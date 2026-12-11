#!/bin/bash
# Builds NidaAudio.driver (the loopback sound device, see NidaAudio.c) into
# the folder given, for this Mac's kind of processor — or for those named in
# NIDA_AUDIO_ARCHS ("arm64 x86_64"). It installs nothing.
#   macos/nida-audio/build.sh <folder to build into>
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"
OUT="${1:?the folder to build into}"
DRIVER="$OUT/NidaAudio.driver"
rm -rf "$DRIVER"
mkdir -p "$DRIVER/Contents/MacOS"
cp "$HERE/Info.plist" "$DRIVER/Contents/Info.plist"
ARCHS=()
for arch in ${NIDA_AUDIO_ARCHS:-$(uname -m)}; do ARCHS+=(-arch "$arch"); done
xcrun clang -bundle -O2 -std=c11 "${ARCHS[@]}" -mmacosx-version-min=12.0 \
  -Wall -Wextra -Werror -fvisibility=hidden \
  -framework CoreAudio -framework CoreFoundation \
  -o "$DRIVER/Contents/MacOS/NidaAudio" "$HERE/NidaAudio.c"
echo "$DRIVER"
